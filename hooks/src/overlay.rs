//! The in-game overlay: "5th Echelon Enhanced" in the launcher's look, dark or light as the
//! launcher was when it started the game (docs/brand.md, "The overlay").
//!
//! - A toast when the game starts (how to open the overlay), one for each
//!   invite, and a banner when the server can't be reached.
//! - F5 (or the key the player chose in the launcher) opens a panel (it or Esc closes it) with Players, Invites, Match (the
//!   lobby's player counts, and choosing your match: a new one or an open one) and Server.
//! - In beta mode only (0.5.7, beta.rs): a Beta tab (the build's known issues, what to test, a
//!   bug report), a bug report key (F9 unless chosen), and three quick questions after a match.
//!
//! Sizes are designed for 1080p and scale with the screen height. Fonts are
//! rasterised at the size they're drawn at, and again when the screen's size
//! changes: the renderer has no mipmaps, so shrinking a bigger font made text
//! jagged below 1080p.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use hudhook::ImguiRenderLoop;
use imgui::Condition;
use imgui::FontId;
use imgui::StyleColor;
use imgui::StyleVar;
use imgui::Ui;
use server_api::misc::InviteEvent;
use server_api::users::User;
use tracing::info;
use tracing::warn;
use windows::core::PCSTR;
use windows::Win32::System::LibraryLoader::GetModuleHandleA;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_F4;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RIGHT;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::UI::WindowsAndMessaging::SC_CLOSE;
use windows::Win32::UI::WindowsAndMessaging::WM_ACTIVATEAPP;
use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;
use windows::Win32::UI::WindowsAndMessaging::WM_SYSCOMMAND;
use windows::Win32::UI::WindowsAndMessaging::WM_SYSKEYDOWN;

use crate::chat;
use crate::community;
use crate::uplay_r1_loader::Event;
use crate::uplay_r1_loader::EVENTS;

/// Our name and release, from release.toml.
const PRODUCT: &str = env!("FE_PRODUCT");
const RELEASE: &str = env!("FE_RELEASE");

/// `ImGuiWindowFlags_NavFlattened` (imgui 1.89; imgui-rs has no name for it): the keyboard and
/// the controller move between the side menu and the pane as one.
// SAFETY: a flag imgui defines; imgui-rs passes the bits through.
const NAV_FLATTENED: imgui::WindowFlags = unsafe { imgui::WindowFlags::from_bits_unchecked(1 << 23) };
static NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(30);
static INITIAL_POPUP_DURATION: Duration = Duration::from_secs(10);
/// The start toast shows by this long after the game started, with no key or click.
static INITIAL_POPUP_LATEST: Duration = Duration::from_secs(60);
static NOTICE_DURATION: Duration = Duration::from_secs(5);
/// How long what just went wrong (a join that failed, and why) stays up.
static PROBLEM_DURATION: Duration = Duration::from_secs(15);
/// How often the player list refreshes while the panel is open (it's every
/// 15 s otherwise), so friends starting their game show up quickly.
static PANEL_REFRESH: Duration = Duration::from_secs(5);
/// Esc stopped the quick start's navigation (from the window's key message, which can't reach
/// the overlay's state): the next frame says so.
static ESC_STOPPED: AtomicBool = AtomicBool::new(false);
/// The game lost focus (`WM_ACTIVATEAPP`) since the last frame: an open panel closes.
static FOCUS_LOST: AtomicBool = AtomicBool::new(false);
/// A panic caught in the render callback has been logged (the rest of that frame is skipped).
static RENDER_PANIC_SAID: AtomicBool = AtomicBool::new(false);

/// The screen height the sizes below are designed for.
const DESIGN_HEIGHT: f32 = 1080.0;
/// The font atlas is rebuilt when the screen scale moves to another step of
/// this size, so dragging a window's edge doesn't rebuild it every frame. In
/// between, the fonts are scaled by less than 3%.
const FONT_SCALE_STEP: f32 = 0.05;
const BODY_PX: f32 = 17.0;
const HEADING_PX: f32 = 23.0;
const BRAND_PX: f32 = 21.0;
const CAPS_PX: f32 = 14.0;
/// A card's title (the launcher's card titles: Plex Sans Condensed Bold, 18 px).
const TITLE_PX: f32 = 19.0;

/// The overlay's colours: the launcher's tokens (launcher-slint/ui/theme.slint), dark and light,
/// as the launcher looked when it started the game (`OverlayTheme` in uplay.toml). The panel is
/// a little see-through over the game; text keeps the launcher's contrast on it.
struct Look {
    bg: [f32; 4],
    surface: [f32; 4],
    surface_hover: [f32; 4],
    line: [f32; 4],
    /// The current tab's ground (the launcher's `selected`).
    selected: [f32; 4],
    /// A card's ground and edge (the launcher's `surface` and `line`): a pane's groups.
    card: [f32; 4],
    card_line: [f32; 4],
    fg: [f32; 4],
    muted: [f32; 4],
    /// HUD labels (Plex Mono caps): quieter than `muted`.
    label: [f32; 4],
    offline: [f32; 4],
    accent: [f32; 4],
    accent_hover: [f32; 4],
    accent_soft: [f32; 4],
    on_accent: [f32; 4],
    /// Online, connected: the accent (one accent; the words say it too).
    ok: [f32; 4],
    bad: [f32; 4],
    on_bad: [f32; 4],
    warn: [f32; 4],
    /// Chat: the player's own lines (the launcher's `me`).
    me: [f32; 4],
    /// Over the game behind the panel.
    dim: [f32; 4],
    /// The mark (docs/brand.md): its tile and edge, the four units behind from the back, the
    /// front one.
    tile: [f32; 4],
    tile_edge: [f32; 4],
    units: [[f32; 4]; 4],
    front: [f32; 4],
}

const DARK: Look = Look {
    bg: rgba(0x0a0e0f, 0.95),
    surface: rgba(0x151e1f, 1.0),
    surface_hover: rgba(0x1c2827, 1.0),
    line: rgba(0x263434, 1.0),
    selected: rgba(0x101c16, 1.0),
    card: rgba(0x0f1617, 1.0),
    card_line: rgba(0x1d2829, 1.0),
    fg: rgba(0xe3ece6, 1.0),
    muted: rgba(0xa9bab3, 1.0),
    label: rgba(0x84968f, 1.0),
    offline: rgba(0x84968f, 0.6),
    accent: rgba(0x9be05a, 1.0),
    accent_hover: rgba(0xb2ea7c, 1.0),
    accent_soft: rgba(0x9be05a, 0.16),
    on_accent: rgba(0x071003, 1.0),
    ok: rgba(0x9be05a, 1.0),
    bad: rgba(0xff7a6b, 1.0),
    on_bad: rgba(0x1a0503, 1.0),
    warn: rgba(0xf0b44c, 1.0),
    me: rgba(0xd9b45a, 1.0),
    dim: [0.012, 0.02, 0.024, 0.6],
    tile: rgba(0x141c20, 1.0),
    tile_edge: rgba(0x2b363c, 1.0),
    units: [rgba(0x4a5a62, 1.0), rgba(0x5d7079, 1.0), rgba(0x73878f, 1.0), rgba(0x93a4ad, 1.0)],
    front: rgba(0x8fd14f, 1.0),
};

const LIGHT: Look = Look {
    bg: rgba(0xf2f4f1, 0.97),
    surface: rgba(0xe3e9e2, 1.0),
    surface_hover: rgba(0xd6dfd5, 1.0),
    line: rgba(0xc9d3c8, 1.0),
    selected: rgba(0xe2efd6, 1.0),
    card: rgba(0xffffff, 1.0),
    card_line: rgba(0xd9e0d8, 1.0),
    fg: rgba(0x101713, 1.0),
    muted: rgba(0x3a4842, 1.0),
    label: rgba(0x56655e, 1.0),
    offline: rgba(0x56655e, 0.6),
    accent: rgba(0x3b7a12, 1.0),
    accent_hover: rgba(0x468d18, 1.0),
    accent_soft: rgba(0x3b7a12, 0.14),
    on_accent: rgba(0xffffff, 1.0),
    ok: rgba(0x3b7a12, 1.0),
    bad: rgba(0xb3261e, 1.0),
    on_bad: rgba(0xffffff, 1.0),
    warn: rgba(0x8a5600, 1.0),
    me: rgba(0x7a5a06, 1.0),
    dim: [0.10, 0.13, 0.11, 0.45],
    tile: rgba(0xe6ebe6, 1.0),
    tile_edge: rgba(0xc4cec6, 1.0),
    units: [rgba(0xa9b6b0, 1.0), rgba(0x8a9a93, 1.0), rgba(0x6b7d75, 1.0), rgba(0x4f6159, 1.0)],
    front: rgba(0x3b7a12, 1.0),
};

/// The look the launcher chose for this game.
fn pal() -> &'static Look {
    if hooks_config::get().is_some_and(|c| c.overlay_theme == hooks_config::OverlayTheme::Light) {
        &LIGHT
    } else {
        &DARK
    }
}

#[allow(clippy::cast_precision_loss)]
const fn rgba(hex: u32, alpha: f32) -> [f32; 4] {
    [((hex >> 16) & 0xff) as f32 / 255.0, ((hex >> 8) & 0xff) as f32 / 255.0, (hex & 0xff) as f32 / 255.0, alpha]
}

/// 5th Echelon Enhanced's mark (docs/brand.md; the launcher's `EchelonMark`): five units
/// stepped back on a diagonal, the fifth in front in the accent, on its rounded tile or alone.
fn draw_mark(dl: &imgui::DrawListMut<'_>, at: [f32; 2], size: f32, tile: bool) {
    let p = pal();
    let u = size / 100.0;
    let (k, ox, oy) = if tile {
        (1.0, 0.0, 0.0)
    } else {
        (1.3, (50.0 - 51.0 * 1.3) * u, (50.0 - 47.0 * 1.3) * u)
    };
    if tile {
        let a = [at[0] + 4.0 * u, at[1] + 4.0 * u];
        let b = [a[0] + 92.0 * u, a[1] + 92.0 * u];
        dl.add_rect(a, b, p.tile).filled(true).rounding(18.0 * u).build();
        dl.add_rect(a, b, p.tile_edge).rounding(18.0 * u).thickness((2.0 * u).max(1.0)).build();
    }
    let unit = |x: f32, y: f32, color: [f32; 4]| {
        let a = [at[0] + ox + x * u * k, at[1] + oy + y * u * k];
        dl.add_rect(a, [a[0] + 14.0 * u * k, a[1] + 14.0 * u * k], color).filled(true).rounding(2.0 * u * k).build();
    };
    #[allow(clippy::cast_precision_loss)]
    for (i, color) in p.units.iter().enumerate() {
        let i = i as f32;
        unit(16.0 + 14.0 * i, 68.0 - 14.0 * i, *color);
    }
    unit(72.0, 12.0, p.front);
}

/// The size of `text` drawn by [`draw_spaced`].
fn spaced_size(ui: &Ui, text: &str, gap: f32) -> [f32; 2] {
    let mut w = 0.0;
    let mut h: f32 = 0.0;
    let mut buf = [0u8; 4];
    for (i, c) in text.chars().enumerate() {
        let t = ui.calc_text_size(c.encode_utf8(&mut buf));
        w += t[0] + if i > 0 { gap } else { 0.0 };
        h = h.max(t[1]);
    }
    [w, h]
}

/// Text with `gap` between its letters (imgui has no letter spacing): the launcher's widely
/// spaced Plex Mono caps.
fn draw_spaced(ui: &Ui, dl: &imgui::DrawListMut<'_>, at: [f32; 2], color: [f32; 4], text: &str, gap: f32) {
    let mut x = at[0];
    let mut buf = [0u8; 4];
    for c in text.chars() {
        let s = c.encode_utf8(&mut buf);
        dl.add_text([x, at[1]], color, &*s);
        x += ui.calc_text_size(&*s)[0] + gap;
    }
}

/// A tab's icon, stroked as the launcher's (launcher-slint/ui/chrome.slint `Icons`: 24 by 24,
/// 1.8 wide, round ends), `size` square at `at`. Friends, Chat and Match are the launcher's own;
/// Find players a magnifier, Invites an envelope, Server the launcher's servers.
fn draw_icon(dl: &imgui::DrawListMut<'_>, at: [f32; 2], size: f32, tab: Tab, color: [f32; 4]) {
    let k = size / 24.0;
    let p = |x: f32, y: f32| [at[0] + x * k, at[1] + y * k];
    let w = (1.8 * k).max(1.0);
    let line = |pts: &[(f32, f32)]| {
        let pts: Vec<[f32; 2]> = pts.iter().map(|&(x, y)| p(x, y)).collect();
        dl.add_polyline(pts, color).thickness(w).build();
    };
    let circle = |x: f32, y: f32, r: f32| {
        dl.add_circle(p(x, y), r * k, color).thickness(w).num_segments(24).build();
    };
    let curve = |a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)| {
        dl.add_bezier_curve(p(a.0, a.1), p(b.0, b.1), p(c.0, c.1), p(d.0, d.1), color).thickness(w).build();
    };
    let boxed = |x0: f32, y0: f32, x1: f32, y1: f32| {
        dl.add_rect(p(x0, y0), p(x1, y1), color).rounding(2.0 * k).thickness(w).build();
    };
    match tab {
        Tab::Friends => {
            circle(9.0, 8.0, 3.2);
            curve((3.0, 19.0), (3.6, 15.8), (6.0, 14.0), (9.0, 14.0));
            curve((9.0, 14.0), (12.0, 14.0), (14.4, 15.8), (15.0, 19.0));
            circle(17.0, 9.0, 2.4);
            curve((16.5, 13.6), (18.9, 13.8), (20.5, 15.4), (21.0, 18.0));
        }
        Tab::Chat => line(&[(4.0, 5.0), (20.0, 5.0), (20.0, 16.0), (9.0, 16.0), (4.0, 20.0), (4.0, 5.0)]),
        Tab::Players => {
            circle(10.5, 10.5, 6.0);
            line(&[(15.0, 15.0), (20.0, 20.0)]);
        }
        Tab::Invites => {
            boxed(3.0, 6.0, 21.0, 18.0);
            line(&[(3.5, 7.0), (12.0, 13.0), (20.5, 7.0)]);
        }
        Tab::Match => {
            boxed(3.0, 4.0, 21.0, 20.0);
            line(&[(3.0, 9.0), (21.0, 9.0)]);
            line(&[(8.0, 13.0), (16.0, 13.0)]);
            line(&[(8.0, 16.0), (13.0, 16.0)]);
        }
        Tab::Server => {
            boxed(4.0, 4.0, 20.0, 10.0);
            boxed(4.0, 14.0, 20.0, 20.0);
            line(&[(7.5, 7.0), (7.6, 7.0)]);
            line(&[(7.5, 17.0), (7.6, 17.0)]);
        }
        // A flask: what's being tried out.
        Tab::Beta => {
            line(&[(8.5, 3.5), (15.5, 3.5)]);
            line(&[(10.0, 3.5), (10.0, 9.5), (4.5, 19.0), (5.5, 20.5), (18.5, 20.5), (19.5, 19.0), (14.0, 9.5), (14.0, 3.5)]);
            line(&[(7.0, 15.0), (17.0, 15.0)]);
        }
    }
}

/// How far a card's right edge sits in from the content region's (its padding), while one is
/// drawn: rows and fields inside it take it off their width. The render thread's only.
static CARD_INSET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn card_inset() -> f32 {
    f32::from_bits(CARD_INSET.load(Ordering::Relaxed))
}

fn theme_colors(style: &mut imgui::Style) {
    let c = &mut style.colors;
    c[StyleColor::Text as usize] = pal().fg;
    c[StyleColor::TextDisabled as usize] = pal().muted;
    c[StyleColor::WindowBg as usize] = pal().bg;
    c[StyleColor::ChildBg as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::PopupBg as usize] = pal().bg;
    c[StyleColor::Border as usize] = pal().line;
    c[StyleColor::BorderShadow as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::FrameBg as usize] = pal().surface;
    c[StyleColor::FrameBgHovered as usize] = pal().surface_hover;
    c[StyleColor::FrameBgActive as usize] = pal().surface_hover;
    c[StyleColor::TitleBg as usize] = pal().bg;
    c[StyleColor::TitleBgActive as usize] = pal().bg;
    c[StyleColor::TitleBgCollapsed as usize] = pal().bg;
    c[StyleColor::ScrollbarBg as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::ScrollbarGrab as usize] = pal().surface;
    c[StyleColor::ScrollbarGrabHovered as usize] = pal().surface_hover;
    c[StyleColor::ScrollbarGrabActive as usize] = pal().surface_hover;
    c[StyleColor::CheckMark as usize] = pal().accent;
    c[StyleColor::SliderGrab as usize] = pal().accent;
    c[StyleColor::SliderGrabActive as usize] = pal().accent_hover;
    c[StyleColor::Button as usize] = pal().surface;
    c[StyleColor::ButtonHovered as usize] = pal().surface_hover;
    c[StyleColor::ButtonActive as usize] = pal().surface_hover;
    c[StyleColor::Header as usize] = pal().accent_soft;
    c[StyleColor::HeaderHovered as usize] = pal().accent_soft;
    c[StyleColor::HeaderActive as usize] = pal().accent_soft;
    c[StyleColor::Separator as usize] = pal().line;
    c[StyleColor::SeparatorHovered as usize] = pal().line;
    c[StyleColor::SeparatorActive as usize] = pal().line;
    c[StyleColor::ResizeGrip as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::ResizeGripHovered as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::ResizeGripActive as usize] = [0.0, 0.0, 0.0, 0.0];
    c[StyleColor::TextSelectedBg as usize] = pal().accent_soft;
    c[StyleColor::NavHighlight as usize] = pal().accent;
}

/// Sizes at 1080p, multiplied by `s` for the current screen.
fn theme_sizes(style: &mut imgui::Style, s: f32) {
    style.window_rounding = 10.0 * s;
    style.child_rounding = 8.0 * s;
    style.frame_rounding = 4.0 * s;
    style.popup_rounding = 8.0 * s;
    style.grab_rounding = 7.0 * s;
    style.scrollbar_rounding = 7.0 * s;
    style.window_border_size = 1.0;
    style.child_border_size = 0.0;
    style.frame_border_size = 0.0;
    style.window_padding = [18.0 * s, 16.0 * s];
    style.frame_padding = [14.0 * s, 9.0 * s];
    style.item_spacing = [10.0 * s, 10.0 * s];
    style.item_inner_spacing = [8.0 * s, 6.0 * s];
    style.scrollbar_size = 10.0 * s;
}

struct Fonts {
    strong: FontId,
    /// Titles: Plex Sans Condensed Bold, in caps (the launcher's page and dialog titles).
    heading: FontId,
    /// The wordmark's "5TH ECHELON" in the panel's header.
    brand: FontId,
    /// HUD labels: Plex Mono, in caps (sections, the release, "ENHANCED").
    caps: FontId,
    /// A card's title: Plex Sans Condensed Bold, smaller than `heading`.
    title: FontId,
}

// SAFETY: a FontId is a pointer into the font atlas, which the imgui context
// owns for as long as the overlay lives. The ids are only used on the render
// thread (in `render`), never dereferenced elsewhere; hudhook merely requires
// the render loop to be Send + Sync.
unsafe impl Send for Fonts {}
unsafe impl Sync for Fonts {}

/// The header's ping, saying which it is: the round trip to the relay (the NAT helper the game
/// uses, where its traffic goes), else the server's response time (an API call's, server work
/// included) until the relay has answered; nothing when neither is known.
fn header_ping(relay_ms: Option<u16>, server: Option<Duration>) -> Option<String> {
    relay_ms
        .map(|ms| format!("relay {ms} ms"))
        .or_else(|| server.map(|d| format!("server {} ms", d.as_millis())))
}

/// Our ping to a player in our room as the overlay's rows say it: an estimate, so "about"
/// (the fonts have no "≈"); nothing for a server that couldn't estimate it (0).
fn room_ping_text(estimate_ms: u32) -> Option<String> {
    (estimate_ms > 0).then(|| format!("ping about {estimate_ms} ms"))
}

/// Who a row is: a match player by the server's user id, a friend by name (a friend's id is
/// another kind of id).
#[derive(Clone, Copy)]
enum RowWho<'a> {
    Id(&'a str),
    Name(&'a str),
}

/// Our estimated ping to `who` from `pings` (the server's: user id, name, ms; asked at `at`),
/// while fresh.
fn room_ping_of(pings: &[(String, String, u32)], at: Option<Instant>, who: RowWho<'_>, now: Instant) -> Option<String> {
    if at.is_none_or(|at| now.duration_since(at) > ROOM_PINGS_FRESH) {
        return None;
    }
    pings
        .iter()
        .find(|(id, name, _)| match who {
            RowWho::Id(want) => id == want,
            RowWho::Name(want) => name.eq_ignore_ascii_case(want),
        })
        .and_then(|(.., ms)| room_ping_text(*ms))
}

/// How often the Match and Friends tabs ask for our estimated pings, and how long they show.
const ROOM_PINGS_EVERY: Duration = Duration::from_secs(10);
const ROOM_PINGS_FRESH: Duration = Duration::from_secs(60);

/// The screen scale for a screen this high (1.0 at 1080p).
fn screen_scale(height: f32) -> f32 {
    if height > 0.0 {
        (height / DESIGN_HEIGHT).clamp(0.6, 3.0)
    } else {
        1.0
    }
}

/// The scale the font atlas is built at for screen scale `s`.
fn font_scale_for(s: f32) -> f32 {
    (s / FONT_SCALE_STEP).round() * FONT_SCALE_STEP
}

/// The characters the fonts carry: Latin-1, and the punctuation and arrows the overlay's own
/// text uses (dashes, curly quotes, "…", "›" as in "Settings › Beta testing") and arrows. imgui's default
/// is Latin-1 alone, and drew those as "?" (0.5.7's gamebox run). Pairs, zero-terminated.
static GLYPHS: [u32; 7] = [0x0020, 0x00FF, 0x2010, 0x203A, 0x2190, 0x2193, 0];

/// Adds the fonts at `scale` times their 1080p size. The atlas still has to be
/// built and uploaded.
fn add_fonts(ctx: &mut imgui::Context, scale: f32) -> Fonts {
    let mut add = |data: &'static [u8], px: f32, name: &str| {
        ctx.fonts().add_font(&[imgui::FontSource::TtfData {
            data,
            size_pixels: (px * scale).round(),
            config: Some(imgui::FontConfig {
                name: Some(String::from(name)),
                glyph_ranges: imgui::FontGlyphRanges::from_slice(&GLYPHS),
                ..imgui::FontConfig::default()
            }),
        }])
    };
    // The first font added is imgui's default: body text.
    add(include_bytes!("../fonts/IBMPlexSans-Regular.ttf"), BODY_PX, "IBM Plex Sans");
    let strong = add(include_bytes!("../fonts/IBMPlexSans-SemiBold.ttf"), BODY_PX, "IBM Plex Sans SemiBold");
    let heading = add(include_bytes!("../fonts/IBMPlexSansCondensed-Bold.ttf"), HEADING_PX, "IBM Plex Sans Condensed Bold");
    let brand = add(include_bytes!("../fonts/IBMPlexSansCondensed-Bold.ttf"), BRAND_PX, "IBM Plex Sans Condensed Bold (brand)");
    let caps = add(include_bytes!("../fonts/IBMPlexMono-Regular.ttf"), CAPS_PX, "IBM Plex Mono");
    let title = add(include_bytes!("../fonts/IBMPlexSansCondensed-Bold.ttf"), TITLE_PX, "IBM Plex Sans Condensed Bold (title)");
    Fonts {
        strong,
        heading,
        brand,
        caps,
        title,
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum Engine {
    DX9,
    DX11,
}

impl Engine {
    pub fn detect() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        let fname = exe.file_name()?.to_str()?.to_lowercase();
        match fname.as_str() {
            "blacklist_game.exe" => Some(Self::DX9),
            "blacklist_dx11_game.exe" => Some(Self::DX11),
            _ => None,
        }
    }

    /// As the sign-in tells the server ("dx9", "dx11").
    pub fn name(self) -> &'static str {
        match self {
            Self::DX9 => "dx9",
            Self::DX11 => "dx11",
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
enum UiState {
    Show,
    #[default]
    Hide,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Tab {
    #[default]
    Friends,
    Chat,
    Players,
    Invites,
    Match,
    Server,
    /// In beta mode only: last, so the others keep their places.
    Beta,
}

impl Tab {
    const ALL: [Tab; 7] = [Tab::Friends, Tab::Chat, Tab::Players, Tab::Invites, Tab::Match, Tab::Server, Tab::Beta];

    /// The tabs shown: the Beta tab only in beta mode.
    fn shown() -> &'static [Tab] {
        if crate::beta::on() {
            &Self::ALL
        } else {
            &Self::ALL[..Self::ALL.len() - 1]
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Friends => "Friends",
            Tab::Chat => "Chat",
            Tab::Players => "Find players",
            Tab::Invites => "Invites",
            Tab::Match => "Match",
            Tab::Server => "Server",
            Tab::Beta => "Beta",
        }
    }
}

/// A stable number for a server-given id, for ImGui labels.
fn ui_id(id: &str) -> u64 {
    use std::hash::Hash as _;
    use std::hash::Hasher as _;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    h.finish()
}

/// What a block does, as the launcher says it.
const BLOCK_MEANS: &str = "Neither of you can message, invite or friend the other, you don't see each other online, and quick match leaves out matches they're in.";

/// A row button and what it does to the player on that row.
#[derive(Clone, Copy)]
enum RowAction {
    Invite,
    Join,
    /// The ⋯ menu (Block and Remove, which ask first).
    More,
    Change(community::FriendChange, &'static str),
}

struct Invite {
    event: InviteEvent,
    clicked: bool,
    received: Instant,
}

/// A beta tester's bug report being written (BP13), with what goes with it, taken as the form
/// opened: where the bug was, not where the player is once they've written it.
struct BugForm {
    text: String,
    category: usize,
    severity: usize,
    room: u32,
    round: u32,
    replay_at: f64,
    /// The line to write takes the keyboard on the form's first frame.
    focus: bool,
}

/// The quick questions after a beta match (BP15): its room and round, when it ended, and the
/// answers so far (indexes into `beta::LAG`, `HITS`, `BROKE`).
struct Rating {
    room: u32,
    round: u32,
    at: Instant,
    lag: Option<usize>,
    hits: Option<usize>,
    broke: Option<usize>,
}

impl Rating {
    fn answered(&self) -> bool {
        self.lag.is_some() || self.hits.is_some() || self.broke.is_some()
    }
}

/// The quick questions are offered this long after a match.
const RATING_FOR: Duration = Duration::from_secs(60);

/// A short result message of our own (signing in again).
struct LocalNotice {
    text: String,
    error: bool,
    at: Instant,
}

struct MyRenderLoop {
    tx: mpsc::Sender<Event>,
    /// For the developer window (OverlayDebug).
    username: String,
    ui_state: UiState,
    tab: Tab,
    f5_down: bool,
    esc_down: bool,
    invite_notification: Option<(Instant, String)>,
    new_invites: crossbeam_channel::Receiver<Result<Option<InviteEvent>, crate::api::Error>>,
    active_invites: Vec<Invite>,
    connection_error: Option<crate::api::Error>,
    /// Where this frame's error banner ends, an f32's bits (0: none shown): lines drawn under it start below,
    /// not on top of it (a refused game's reason was hidden by "taking you online", 0.5.7).
    error_bottom: std::sync::atomic::AtomicU32,
    /// When the start toast goes: from the player's first key or click (past the game's intro
    /// videos, at its title), or [`INITIAL_POPUP_LATEST`] after the game started; `None` until
    /// then. Counted from the DLL's start it ran out during the intro, unseen.
    initial_popup: Option<Instant>,
    started: Instant,
    fonts: Option<Fonts>,
    /// Screen scale for this frame (1.0 at 1080p).
    s: f32,
    /// The scale the font atlas was built at.
    font_scale: f32,
    /// A new font atlas couldn't be uploaded: keep the one we have.
    font_rebuild_failed: bool,
    data: community::Snapshot,
    local_notice: Option<LocalNotice>,
    relogin: Option<std::thread::JoinHandle<bool>>,
    /// When the panel last asked for fresh data.
    last_refresh: Instant,
    /// What's typed in Find players.
    search_text: String,
    /// Whether Find players has searched since the panel opened.
    searched: bool,
    /// A row's ⋯ menu asking first (Block or Remove), with the player's id: the menu shows what
    /// it does and Block / Remove or Cancel (the launcher's words).
    confirming: std::sync::Mutex<Option<(community::FriendChange, String)>>,
    /// The Match tab's report being written: the player (id, name), the reason picked and
    /// our words; and when it last asked who's in the match.
    reporting: std::sync::Mutex<(Option<(String, String, usize, String)>, Option<Instant>)>,
    /// When the Match or Friends tab last asked for our estimated pings to our room's players.
    room_pings_asked: std::sync::Mutex<Option<Instant>>,
    /// The panel just opened: log what it's drawn with on the next frame.
    log_draw_state: bool,
    /// Chat as last read (each frame the panel shows), the room shown, the open conversation,
    /// and what's typed.
    chat: chat::View,
    chat_room: server_api::chat::Room,
    chat_with: Option<String>,
    chat_text: String,
    /// Keep the typing focus after sending.
    chat_refocus: bool,
    /// The height the chat's line to write took last frame (the field and any note under it),
    /// so the log above leaves exactly that room.
    chat_input_h: f32,
    /// The controller's buttons last frame (`pad::poll`).
    pad_held: u16,
    /// The controller's buttons pressed this frame, for `render` (B, LB, RB).
    pad_pressed: u16,
    /// A popup (a row's menu, a question) or a text field was open last frame: B closes that,
    /// not the panel.
    popup_was_open: bool,
    text_was_active: bool,
    /// Where the keyboard or controller focus goes next: 2 the current tab (this frame), then
    /// 1 the pane's first control (the next frame); a pane with none leaves it on the tab.
    focus_step: u8,
    /// The keyboard or controller is on a tab (Right then goes into the pane).
    tab_has_focus: bool,
    /// Enter and Right, as they were last frame.
    enter_down: bool,
    right_down: bool,
    /// Beta mode only: the bug report being written, the quick questions after a match, and the
    /// bug report key as it was last frame.
    bug: Option<BugForm>,
    rating: Option<Rating>,
    bug_down: bool,
}

/// Builds the Uplay event that hands an accepted invitation to the game.
///
/// The event kind decides which join route the game takes from there; see
/// [`hooks_config::InviteAcceptEvent`].
pub(crate) fn invite_accept_event(user_id: String) -> Event {
    match hooks_config::get().map(|cfg| cfg.invite_accept_event).unwrap_or_default() {
        hooks_config::InviteAcceptEvent::Friends => Event::FriendsGameInviteAccepted(user_id),
        hooks_config::InviteAcceptEvent::Party => Event::PartyGameInviteAccepted(user_id),
    }
}

/// Where the player fixes their setup: the tool that manages this install
/// (the override file's `[Managed]`), or the launcher.
fn setup_tool() -> String {
    hooks_config::get()
        .and_then(|cfg| cfg.managed.as_ref())
        .map_or_else(|| String::from("the 5th Echelon launcher"), |m| m.by.clone())
}

/// What to do when the server can't be reached: the managing tool's own
/// advice if it gave some.
fn server_fix_hint() -> String {
    hooks_config::get()
        .and_then(|cfg| cfg.managed.as_ref())
        .and_then(|m| m.help_text.clone())
        .unwrap_or_else(|| format!("If this lasts, open {} and check that the server shows as online.", setup_tool()))
}

/// What a connection error means for the player, and what to do about it.
fn describe_error(err: &crate::api::Error) -> (&'static str, String) {
    // Closed for maintenance (0.5.2): every call's sign-out is that, until a sign-in goes through.
    if let Some(why) = crate::api::closed_now() {
        return ("Closed for maintenance", why);
    }
    let fix = server_fix_hint();
    let tool = setup_tool();
    match err {
        crate::api::Error::MissingUrl => ("5th Echelon isn't set up", format!("No server is set for the game. Open {tool} and set up a server.")),
        crate::api::Error::LoginFailure | crate::api::Error::InvalidToken(_) => (
            "Couldn't sign in to the server",
            format!("Your account or password was refused. Open {tool} and sign in again."),
        ),
        // Calls sign in again on their own; this is what's left when that failed too.
        crate::api::Error::GRPCStatus(e) if e.code() == tonic::Code::Unauthenticated => {
            ("Signed out by the server", format!("Signing in again didn't work. Open {tool} and sign in again."))
        }
        // An outdated game, or a ban: nothing is tried again until the game restarts, so not
        // "reconnecting". The server's words say what to do ("Start the game from the
        // launcher to update it").
        crate::api::Error::Refused(why) if why.starts_with("too many") => (
            "Waiting to sign in again",
            String::from("The server had too many sign-ins from this game; it tries again in a few minutes."),
        ),
        // A maintenance window that keeps all but testers out (0.5.2): it said "sign in again".
        crate::api::Error::Refused(why) if why.starts_with("Closed for maintenance") => ("Closed for maintenance", why.clone()),
        crate::api::Error::Refused(why) => ("The server refused this game", why.clone()),
        // Refused after signing in: a beta's test server that no longer takes this tester (removed
        // or paused by its admins), or a ban. The server's words say why; it isn't lost.
        crate::api::Error::GRPCStatus(e) if e.code() == tonic::Code::PermissionDenied && !e.message().is_empty() => {
            ("The server refused this game", hooks_config::text::clip(e.message(), 300))
        }
        _ => ("Lost the 5th Echelon server", format!("Reconnecting now. Invites are paused until it's back. {fix}")),
    }
}

/// What's wrong when other players can't reach this PC, and what to do about it.
fn describe_unreachable(why: crate::hooks::nat::Unreachable) -> String {
    use crate::hooks::nat::Unreachable;
    let port = crate::hooks::nat::helper_port();
    match why {
        Unreachable::NoServer => String::from("The NAT helper (relay) can't be found, so matches with other players won't connect. Check this PC's internet connection."),
        Unreachable::CantSend => {
            format!("Windows won't let the game send to the server (UDP port {port}), so matches with other players won't connect. Allow the game in your firewall or antivirus.")
        }
        Unreachable::NoAnswer => {
            let quiet = crate::hooks::nat::quiet_for().map(|d| format!(" for {} s", d.as_secs())).unwrap_or_default();
            format!(
                "The server hasn't heard from the game{quiet}, so matches with other players won't connect. A firewall or antivirus may be blocking the game's UDP traffic to the server (port {port}). If it lasts, restart the game."
            )
        }
        Unreachable::StoppedAnswering => {
            let quiet = crate::hooks::nat::quiet_for().map(|d| format!(" {} s ago", d.as_secs())).unwrap_or_default();
            format!(
                "The relay stopped answering{quiet}, so other players can't join you and a match through it may have dropped. It's the relay or this PC's internet connection, not a setting: the game registers again by itself when it's back."
            )
        }
        Unreachable::NotRegistered => String::from("The server hasn't registered this game yet, so matches with other players won't connect. If it lasts, restart the game."),
    }
}

impl MyRenderLoop {
    fn s(&self, v: f32) -> f32 {
        v * self.s
    }

    fn with_font<R>(&self, ui: &Ui, pick: impl FnOnce(&Fonts) -> FontId, f: impl FnOnce() -> R) -> R {
        match &self.fonts {
            Some(fonts) => {
                let _t = ui.push_font(pick(fonts));
                f()
            }
            None => f(),
        }
    }

    fn join_session(&self, sender: &User) {
        let event = invite_accept_event(sender.id.clone());
        info!("Invitation accepted, event: {event:?}");
        let _ = self.tx.send(event);
    }

    fn toggle(&mut self) {
        self.ui_state = match self.ui_state {
            UiState::Show => UiState::Hide,
            UiState::Hide => {
                community::refresh();
                self.last_refresh = Instant::now();
                // Open where there's something to act on.
                if !self.active_invites.is_empty() {
                    self.tab = Tab::Invites;
                } else if self.rating.is_some() && crate::beta::on() {
                    // The quick questions after a beta match are on the Beta tab.
                    self.tab = Tab::Beta;
                } else if !self.data.requests_in.is_empty() {
                    self.tab = Tab::Friends;
                }
                self.searched = false;
                UiState::Show
            }
        };
    }

    /// The controller, once a frame: View + Menu opens and closes the panel; while it's open
    /// the d-pad (or the left stick) moves, A presses, B goes back (closing the panel when
    /// nothing else is open), LB and RB change tabs.
    fn poll_pad(&mut self, ctx: &mut imgui::Context, in_front: bool) {
        use crate::pad::button;
        let held = crate::pad::poll();
        let pressed = held & !self.pad_held;
        let changed = held ^ self.pad_held;
        self.pad_held = held;
        self.pad_pressed = 0;
        if held & button::CHORD == button::CHORD && pressed & button::CHORD != 0 && in_front {
            self.toggle();
            let open = self.ui_state == UiState::Show;
            self.focus_step = if open { 2 } else { 0 };
            self.log_draw_state = open;
            // The chord's buttons stay hidden from the game until let go.
            crate::pad::swallow(held);
            crate::game_state::overlay(open, "View + Menu");
            return;
        }
        if self.ui_state != UiState::Show {
            return;
        }
        self.pad_pressed = pressed;
        if pressed & button::RIGHT != 0 && self.tab_has_focus {
            self.focus_step = 1;
        }
        let io = ctx.io_mut();
        for (bit, key) in [
            (button::UP, imgui::Key::GamepadDpadUp),
            (button::DOWN, imgui::Key::GamepadDpadDown),
            (button::LEFT, imgui::Key::GamepadDpadLeft),
            (button::RIGHT, imgui::Key::GamepadDpadRight),
            (button::A, imgui::Key::GamepadFaceDown),
            (button::B, imgui::Key::GamepadFaceRight),
        ] {
            if changed & bit != 0 {
                io.add_key_event(key, held & bit != 0);
            }
        }
    }

    /// The controller's B and shoulder buttons, in `render` (the panel is open).
    fn pad_actions(&mut self) {
        use crate::pad::button;
        let pressed = std::mem::take(&mut self.pad_pressed);
        if pressed & button::B != 0 && !self.popup_was_open && !self.text_was_active {
            self.ui_state = UiState::Hide;
            // B, still held, doesn't reach the game when it's let go.
            crate::pad::swallow(self.pad_held);
            crate::game_state::overlay(false, "B");
            return;
        }
        let tabs = Tab::shown();
        let step = if pressed & button::RB != 0 {
            1
        } else if pressed & button::LB != 0 {
            tabs.len() - 1
        } else {
            0
        };
        if step != 0 {
            let at = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
            self.tab = tabs[(at + step) % tabs.len()];
            self.focus_step = 2;
        }
    }

    /// The keyboard, while the panel is open: Enter presses the focused button as Space does
    /// (imgui 1.89 gives Enter to text fields only), and Right on a tab goes into the pane.
    fn poll_nav_keys(&mut self, ctx: &mut imgui::Context) {
        #[allow(clippy::cast_possible_wrap)]
        let down = |vk: u16| unsafe { GetAsyncKeyState(vk.into()) & 0x8000u16 as i16 != 0 };
        let enter = down(VK_RETURN.0);
        let right = down(VK_RIGHT.0);
        if self.ui_state == UiState::Show && crate::overlay_input::game_in_front() {
            if enter != self.enter_down && !self.text_was_active {
                ctx.io_mut().add_key_event(imgui::Key::Space, enter);
            }
            if right && !self.right_down && self.tab_has_focus {
                self.focus_step = 1;
            }
        }
        self.enter_down = enter;
        self.right_down = right;
    }

    /// Whether the keyboard or the controller has the item just drawn (imgui draws no focus
    /// for the overlay's own buttons: they draw [`Self::focus_ring`] after their content).
    fn nav_focused(ui: &Ui) -> bool {
        ui.is_item_focused() && ui.io().nav_visible
    }

    fn focus_ring(&self, dl: &imgui::DrawListMut<'_>, from: [f32; 2], to: [f32; 2]) {
        dl.add_rect(from, to, pal().accent).rounding(self.s(8.0)).thickness(self.s(2.0)).build();
    }

    fn poll_keys(&mut self) {
        #[allow(clippy::cast_possible_wrap)]
        let down = |vk: u16| unsafe { GetAsyncKeyState(vk.into()) & 0x8000u16 as i16 != 0 };
        let f5 = down(overlay_key().1);
        let in_front = crate::overlay_input::game_in_front();
        if f5 && !self.f5_down && in_front {
            self.toggle();
            self.log_draw_state = self.ui_state == UiState::Show;
            crate::game_state::overlay(self.ui_state == UiState::Show, &overlay_key().0);
        }
        self.f5_down = f5;
        // The bug report key, in beta mode only (none is bound otherwise).
        if let Some(vk) = bug_key() {
            let bug = down(vk);
            if bug && !self.bug_down && in_front {
                if self.ui_state == UiState::Show && self.bug.is_some() {
                    self.ui_state = UiState::Hide;
                    crate::game_state::overlay(false, "bug report key");
                } else {
                    let (room, round) = crate::beta::where_now();
                    self.open_bug_form(room, round);
                }
            }
            self.bug_down = bug;
        }
        let esc = down(VK_ESCAPE.0);
        if esc && !self.esc_down && in_front && self.ui_state == UiState::Show {
            self.ui_state = UiState::Hide;
            crate::game_state::overlay(false, "Esc");
        } else if esc && !self.esc_down && crate::quickstart::navigating() {
            // Esc while navigating: the game in front, or no window in front at all (Wine
            // without a window manager names none; Windows always does). Another program in
            // front keeps its Esc.
            let nothing_in_front = unsafe { GetForegroundWindow() }.0 == 0;
            if (in_front || nothing_in_front) && crate::quickstart::abort() {
                ESC_STOPPED.store(true, Ordering::SeqCst);
            } else if !in_front && !nothing_in_front {
                info!("Esc while navigating, but another program is in front: left to it");
            }
        }
        // Esc while the quick start took the game through its menus (here or from the window's
        // key message): the player takes over.
        if ESC_STOPPED.swap(false, Ordering::SeqCst) {
            self.local_notice = Some(LocalNotice {
                text: "Stopped: the game is yours. Carry on from here.".into(),
                error: false,
                at: Instant::now(),
            });
        }
        self.esc_down = esc;
    }

    fn poll_invites(&mut self) {
        if let Ok(evt) = self.new_invites.try_recv() {
            match evt {
                Err(e) => self.connection_error = Some(e),
                Ok(evt) => {
                    self.connection_error = None;
                    if let Some(mut evt) = evt {
                        // The name is shown in the toast and the Invites tab: as any server text, cut and cleaned.
                        if let Some(sender) = evt.sender.as_mut() {
                            sender.username = hooks_config::text::clip(&sender.username, 32);
                        }
                        if let Some(ref sender) = evt.sender {
                            self.invite_notification.replace((Instant::now(), sender.username.clone()));
                        }
                        // A join the player asked for (the launcher's/overlay's "Join", via
                        // JoinNow) is honoured without a click: only when this game (or the
                        // launcher beside it) asked to join that very friend, not on the
                        // server's word alone, so no server can pull the player into a match
                        // this way. A server-forced join only if the player allowed it; an
                        // ordinary invitation only with auto-join on.
                        let cfg = hooks_config::get();
                        let force_join = evt.force_join && cfg.is_some_and(|c| c.allow_force_join);
                        let requested = evt.requested && evt.sender.as_ref().is_some_and(|s| community::requested_join(&s.id));
                        let auto = requested || force_join || cfg.is_some_and(|c| c.auto_join_invite);
                        if evt.sender.is_some() && auto {
                            self.join_session(&evt.sender.unwrap());
                        } else {
                            self.active_invites.push(Invite {
                                event: evt,
                                clicked: force_join,
                                received: Instant::now(),
                            });
                        }
                    }
                }
            }
        }
        // Answered invites go; unanswered ones expire with their notification.
        self.active_invites.retain(|i| !i.clicked && i.received.elapsed() < NOTIFICATION_TIMEOUT);
    }

    fn poll_relogin(&mut self) {
        if self.relogin.as_ref().is_some_and(std::thread::JoinHandle::is_finished) {
            let ok = self.relogin.take().and_then(|h| h.join().ok()).unwrap_or(false);
            self.local_notice = Some(LocalNotice {
                text: if ok {
                    String::from("Signed in again")
                } else {
                    format!("Couldn't sign in. {}", server_fix_hint())
                },
                error: !ok,
                at: Instant::now(),
            });
            community::refresh();
        }
    }

    // ---------- Toasts and banners ----------

    /// A small window in the top-right corner. `progress` (1 down to 0) draws
    /// the draining bar along its bottom edge.
    fn toast(&self, ui: &Ui, id: &str, progress: Option<f32>, body: impl FnOnce()) {
        let win = ui.io().display_size;
        let margin = self.s(20.0);
        let _p = ui.push_style_var(StyleVar::WindowPadding([self.s(18.0), self.s(14.0)]));
        ui.window(id)
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            .size([self.s(400.0), 0.0], Condition::Always)
            .position([win[0] - margin, margin], Condition::Always)
            .position_pivot([1.0, 0.0])
            .build(|| {
                body();
                if let Some(p) = progress {
                    let pos = ui.window_pos();
                    let size = ui.window_size();
                    let h = self.s(3.0);
                    ui.get_window_draw_list()
                        .add_rect([pos[0], pos[1] + size[1] - h], [pos[0] + size[0] * p.clamp(0.0, 1.0), pos[1] + size[1]], pal().accent)
                        .filled(true)
                        .build();
                }
            });
    }

    /// A title, in the launcher's type: Plex Sans Condensed Bold (a card's title; a pane's is in
    /// caps, as a launcher page's is).
    fn heading(&self, ui: &Ui, text: &str) {
        self.heading_colored(ui, pal().fg, text);
    }

    fn heading_colored(&self, ui: &Ui, color: [f32; 4], text: &str) {
        self.with_font(ui, |f| f.heading, || ui.text_colored(color, text));
    }

    /// A key cap, e.g. F5, inline with the text.
    fn key(&self, ui: &Ui, key: &str) {
        let pad = [self.s(6.0), self.s(2.0)];
        let size = ui.calc_text_size(key);
        let pos = ui.cursor_screen_pos();
        let dl = ui.get_window_draw_list();
        dl.add_rect(pos, [pos[0] + size[0] + pad[0] * 2.0, pos[1] + size[1] + pad[1] * 2.0], pal().accent)
            .filled(true)
            .rounding(self.s(4.0))
            .build();
        dl.add_text([pos[0] + pad[0], pos[1] + pad[1]], pal().on_accent, key);
        ui.dummy([size[0] + pad[0] * 2.0, size[1] + pad[1] * 2.0]);
    }

    /// Starts the start toast's time at the player's first key or click (the game's intro
    /// skipped, or its title left), or a minute after the game started. With the quick start,
    /// when it's done instead: no key is pressed then (the toast waited for the first, often
    /// F5), and a minute can pass before the lobby (the toast ended on the title) (2026-11-15).
    fn start_initial_info(&mut self) {
        if self.initial_popup.is_some() {
            return;
        }
        if crate::quickstart::in_use() {
            if crate::quickstart::done() {
                self.initial_popup = Some(Instant::now() + INITIAL_POPUP_DURATION);
            }
            return;
        }
        // SAFETY: GetAsyncKeyState only reads the keyboard's and mouse's state.
        let pressed = (0x01..=0xFE).any(|vk| unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000 != 0);
        if pressed || self.started.elapsed() >= INITIAL_POPUP_LATEST {
            self.initial_popup = Some(Instant::now() + INITIAL_POPUP_DURATION);
        }
    }

    fn show_initial_info(&self, ui: &Ui) {
        let Some(left) = self.initial_popup.and_then(|until| until.checked_duration_since(Instant::now())) else {
            return;
        };
        // The same corner: a maintenance warning matters more.
        if self.ui_state == UiState::Show || self.invite_notification.is_some() || self.maintenance_warning().is_some() {
            return;
        }
        let progress = left.as_secs_f32() / INITIAL_POPUP_DURATION.as_secs_f32();
        self.toast(ui, "##fe-start", Some(progress), || {
            // The mark (the units alone, at a toast's size) and the name.
            let m = self.s(24.0);
            let at = ui.cursor_screen_pos();
            let title_h = self.with_font(ui, |f| f.heading, || ui.text_line_height());
            {
                let dl = ui.get_window_draw_list();
                draw_mark(&dl, [at[0], at[1] + (title_h - m) / 2.0], m, false);
            }
            ui.dummy([m, title_h]);
            ui.same_line_with_spacing(0.0, self.s(10.0));
            self.heading(ui, PRODUCT);
            let who = crate::api::username().map_or_else(|| String::from("Connecting"), |u| format!("Signed in as {u}"));
            let sub = if self.data.loaded {
                match self.data.online_count() {
                    0 => format!("{who}. No friends online yet."),
                    1 => format!("{who}. 1 friend online."),
                    n => format!("{who}. {n} friends online."),
                }
            } else {
                who
            };
            ui.text_colored(pal().muted, sub);
            if crate::hooks::nat::is_off() {
                ui.text_colored(pal().warn, "Internet play is set to LAN or VPN only: players elsewhere can't join you.");
            }
            ui.text_colored(pal().muted, "Press");
            ui.same_line();
            self.key(ui, &overlay_key().0);
            ui.same_line();
            ui.text_colored(pal().muted, "for friends, invites and match settings");
            if is_function_key() {
                ui.text_colored(pal().muted, format!("(on most laptops, hold Fn and press {})", overlay_key().0));
            }
        });
    }

    /// The maintenance warning to show now, if any.
    fn maintenance_warning(&self) -> Option<(String, String)> {
        let server = self.data.server.as_ref()?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        crate::community::maintenance_warning(&server.maintenance, i64::try_from(now).unwrap_or(i64::MAX))
    }

    /// From 10 minutes before a maintenance window (this server's or the network's): a toast,
    /// under an invite's when both show. Otherwise, a notice from the network's admins its
    /// first 20 seconds (0.5.2's U).
    fn show_maintenance(&self, ui: &Ui) {
        if self.ui_state == UiState::Show || self.invite_notification.is_some() {
            return;
        }
        let Some((heading, text)) = self.maintenance_warning() else {
            let Some((heading, text)) = self
                .data
                .server
                .as_ref()
                .and_then(|s| crate::community::notice_to_show(&s.notices, std::time::Instant::now()))
            else {
                return;
            };
            self.toast(ui, "##fe-notice", None, || {
                self.heading_colored(ui, if heading == "Known issue" { pal().warn } else { pal().accent }, heading);
                let _c = ui.push_style_color(StyleColor::Text, pal().muted);
                ui.text_wrapped(&text);
            });
            return;
        };
        self.toast(ui, "##fe-maintenance", None, || {
            self.heading_colored(ui, pal().warn, &heading);
            let _c = ui.push_style_color(StyleColor::Text, pal().muted);
            ui.text_wrapped(&text);
        });
    }

    fn show_invite_toast(&mut self, ui: &Ui) {
        let Some((received, user)) = self.invite_notification.clone() else {
            return;
        };
        let elapsed = received.elapsed();
        if elapsed > NOTIFICATION_TIMEOUT {
            self.invite_notification = None;
            return;
        }
        if self.ui_state == UiState::Show {
            return;
        }
        let left = NOTIFICATION_TIMEOUT - elapsed;
        let activity = self.data.activity_of(&user).map(String::from);
        let lookalike = self.data.lookalike_of(&user);
        let pending = self.active_invites.iter().any(|i| i.event.sender.as_ref().is_some_and(|s| s.username == user));
        self.toast(ui, "##fe-invite", Some(left.as_secs_f32() / NOTIFICATION_TIMEOUT.as_secs_f32()), || {
            self.heading(ui, &format!("{user} invited you"));
            if let Some(server) = &lookalike {
                ui.text_colored(pal().bad, format!("Not your friend {user} from {server}"));
            }
            if let Some(activity) = &activity {
                ui.text_colored(pal().muted, activity);
            }
            if pending {
                self.key(ui, &overlay_key().0);
                ui.same_line();
                ui.text_colored(pal().muted, format!("accept or decline  ·  {} s", left.as_secs()));
            } else {
                ui.text_colored(pal().muted, "Joining their match...");
            }
        });
    }

    /// A chat message (or several) that came in, as Settings › Notifications says: top right,
    /// unless an invite shows there.
    fn show_chat_toast(&self, ui: &Ui) {
        if self.ui_state == UiState::Show || self.invite_notification.is_some() {
            return;
        }
        let Some(toast) = chat::toast() else { return };
        let left = chat::TOAST_FOR.saturating_sub(toast.at.elapsed());
        self.toast(ui, "##fe-chat", Some(left.as_secs_f32() / chat::TOAST_FOR.as_secs_f32()), || {
            self.heading(ui, &toast.title);
            let _c = ui.push_style_color(StyleColor::Text, pal().fg);
            ui.text_wrapped(&toast.text);
            self.key(ui, &overlay_key().0);
            ui.same_line();
            ui.text_colored(pal().muted, "to answer in Chat");
        });
    }

    fn show_error_banner(&self, ui: &Ui) {
        self.error_bottom.store(0, std::sync::atomic::Ordering::Relaxed);
        // The server can't be reached at all: that says it. Otherwise, other players not
        // reaching this PC: their matches won't connect, and nothing else would say why.
        let (title, detail, colour) = match &self.connection_error {
            Some(err) => {
                let (title, detail) = describe_error(err);
                (title.to_string(), detail.to_string(), pal().bad)
            }
            None if crate::STARTED_OFFLINE.load(std::sync::atomic::Ordering::Relaxed) => (
                String::from("The game was started offline"),
                String::from("It was started with -offline, so it stays offline. Remove it from Steam's launch options (the game's Properties) and start the game again."),
                pal().warn,
            ),
            None => match crate::hooks::nat::unreachable() {
                Some(why) => (String::from("Other players can't reach you"), describe_unreachable(why), pal().warn),
                None => return,
            },
        };
        let win = ui.io().display_size;
        let _p = ui.push_style_var(StyleVar::WindowPadding([self.s(22.0), self.s(14.0)]));
        ui.window("##fe-error")
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            .size([self.s(620.0), 0.0], Condition::Always)
            .position([win[0] / 2.0, self.s(20.0)], Condition::Always)
            .position_pivot([0.5, 0.0])
            .build(|| {
                let pos = ui.window_pos();
                let size = ui.window_size();
                self.error_bottom.store((pos[1] + size[1]).to_bits(), std::sync::atomic::Ordering::Relaxed);
                ui.get_window_draw_list()
                    .add_rect(pos, [pos[0] + self.s(4.0), pos[1] + size[1]], colour)
                    .filled(true)
                    .build();
                self.heading_colored(ui, colour, &title);
                let _c = ui.push_style_color(StyleColor::Text, pal().muted);
                ui.text_wrapped(detail);
            });
    }

    /// What just went wrong, as the server explained it (a join that failed, and why): a card
    /// above the notice line, open panel or not, with a draining bar.
    fn show_problem(&self, ui: &Ui) {
        let Some(problem) = self.data.problem.as_ref() else {
            return;
        };
        let Some(left) = PROBLEM_DURATION.checked_sub(problem.at.elapsed()) else {
            return;
        };
        let win = ui.io().display_size;
        let _p = ui.push_style_var(StyleVar::WindowPadding([self.s(22.0), self.s(14.0)]));
        ui.window("##fe-problem")
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            .size([self.s(620.0), 0.0], Condition::Always)
            .position([win[0] / 2.0, win[1] - self.s(96.0)], Condition::Always)
            .position_pivot([0.5, 1.0])
            .build(|| {
                let pos = ui.window_pos();
                let size = ui.window_size();
                let dl = ui.get_window_draw_list();
                dl.add_rect(pos, [pos[0] + self.s(4.0), pos[1] + size[1]], pal().warn).filled(true).build();
                let h = self.s(3.0);
                let progress = left.as_secs_f32() / PROBLEM_DURATION.as_secs_f32();
                dl.add_rect(
                    [pos[0], pos[1] + size[1] - h],
                    [pos[0] + size[0] * progress.clamp(0.0, 1.0), pos[1] + size[1]],
                    pal().accent,
                )
                .filled(true)
                .build();
                self.heading_colored(ui, pal().warn, &problem.title);
                let _c = ui.push_style_color(StyleColor::Text, pal().muted);
                ui.text_wrapped(&problem.text);
            });
    }

    /// Short results (invite sent, signed in again) at the bottom centre.
    fn show_notice(&self, ui: &Ui) {
        let shared = self.data.notice.as_ref().map(|n| (n.text.as_str(), n.error, n.at));
        let local = self.local_notice.as_ref().map(|n| (n.text.as_str(), n.error, n.at));
        let latest = [shared, local]
            .into_iter()
            .flatten()
            .filter(|(_, _, at)| at.elapsed() < NOTICE_DURATION)
            .max_by_key(|(_, _, at)| *at);
        let Some((text, error, _)) = latest else {
            return;
        };
        let win = ui.io().display_size;
        ui.window("##fe-notice")
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            .position([win[0] / 2.0, win[1] - self.s(48.0)], Condition::Always)
            .position_pivot([0.5, 1.0])
            .build(|| {
                ui.text_colored(if error { pal().bad } else { pal().fg }, text);
            });
    }

    /// While the quick start takes the game through its menus (input held back): why the
    /// mouse and keys don't answer.
    fn show_navigating(&self, ui: &Ui) {
        if !crate::quickstart::navigating() || self.ui_state == UiState::Show {
            return;
        }
        let win = ui.io().display_size;
        ui.window("##fe-navigating")
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            // Under the error banner when one shows (drawn first, this frame).
            .position(
                [
                    win[0] / 2.0,
                    self.s(28.0).max(f32::from_bits(self.error_bottom.load(std::sync::atomic::Ordering::Relaxed)) + self.s(8.0)),
                ],
                Condition::Always,
            )
            .position_pivot([0.5, 0.0])
            .build(|| {
                ui.text_colored(
                    pal().fg,
                    "5th Echelon is taking you online: the mouse and keys are back in a moment. Esc: stop and take over.",
                );
            });
    }

    // ---------- The panel ----------

    fn show_panel(&mut self, ui: &Ui) {
        let win = ui.io().display_size;
        ui.get_background_draw_list().add_rect([0.0, 0.0], win, pal().dim).filled(true).build();

        let size = [self.s(900.0).min(win[0] - self.s(40.0)), self.s(620.0).min(win[1] - self.s(40.0))];
        let _p = ui.push_style_var(StyleVar::WindowPadding([0.0, 0.0]));
        let _r = ui.push_style_var(StyleVar::WindowRounding(self.s(12.0)));
        ui.window("5th Echelon Enhanced##fe-panel")
            .no_decoration()
            .movable(false)
            .resizable(false)
            .size(size, Condition::Always)
            .position([win[0] / 2.0, win[1] / 2.0], Condition::Always)
            .position_pivot([0.5, 0.5])
            .build(|| {
                let header_h = self.s(64.0);
                let footer_h = self.s(46.0);
                self.panel_header(ui, size[0], header_h);
                let body_h = size[1] - header_h - footer_h;
                ui.set_cursor_pos([0.0, header_h]);
                ui.child_window("##fe-nav").flags(NAV_FLATTENED).size([self.s(200.0), body_h]).build(|| self.panel_nav(ui));
                ui.same_line_with_spacing(0.0, 0.0);
                {
                    let _cp = ui.push_style_var(StyleVar::WindowPadding([self.s(26.0), self.s(20.0)]));
                    ui.child_window("##fe-content")
                        .flags(NAV_FLATTENED)
                        .size([0.0, body_h])
                        .always_use_window_padding(true)
                        .build(|| {
                            // The pane's first control takes the focus (after a tab change or
                            // opening with the controller, a frame after its tab did).
                            match self.focus_step {
                                1 => {
                                    ui.set_keyboard_focus_here();
                                    self.focus_step = 0;
                                }
                                2 => self.focus_step = 1,
                                _ => {}
                            }
                            match self.tab {
                                Tab::Friends => self.pane_friends(ui),
                                Tab::Chat => self.pane_chat(ui),
                                Tab::Players => self.pane_players(ui),
                                Tab::Invites => self.pane_invites(ui),
                                Tab::Match => self.pane_match(ui),
                                Tab::Server => self.pane_server(ui),
                                Tab::Beta => self.pane_beta(ui),
                            }
                        });
                }
                self.panel_footer(ui, size, footer_h);
            });
    }

    fn panel_header(&self, ui: &Ui, width: f32, h: f32) {
        let pos = ui.window_pos();
        ui.get_window_draw_list().add_line([pos[0], pos[1] + h], [pos[0] + width, pos[1] + h], pal().line).build();
        let pad = self.s(24.0);

        // The mark on its tile, the wordmark beside it and the release in its box: the
        // launcher's identity (docs/brand.md), as its side menu and title bar show it.
        let mark = self.s(38.0);
        let mut x = pos[0] + pad;
        {
            let dl = ui.get_window_draw_list();
            draw_mark(&dl, [x, pos[1] + (h - mark) / 2.0], mark, true);
        }
        x += mark + self.s(12.0);
        let (name_h, name_w) = self.with_font(
            ui,
            |f| f.brand,
            || {
                let t = ui.calc_text_size("5TH ECHELON");
                (t[1], t[0])
            },
        );
        let sub_gap = self.s(3.2);
        let (sub_h, sub_w) = self.with_font(
            ui,
            |f| f.caps,
            || {
                let t = spaced_size(ui, "ENHANCED", sub_gap);
                (t[1], t[0])
            },
        );
        let top = pos[1] + (h - name_h - sub_h) / 2.0;
        self.with_font(
            ui,
            |f| f.brand,
            || {
                ui.get_window_draw_list().add_text([x, top], pal().fg, "5TH ECHELON");
            },
        );
        self.with_font(
            ui,
            |f| f.caps,
            || {
                let dl = ui.get_window_draw_list();
                draw_spaced(ui, &dl, [x + self.s(1.0), top + name_h], pal().accent, "ENHANCED", sub_gap);
            },
        );
        x += name_w.max(sub_w) + self.s(16.0);
        // Where the release's box ends, in the window: the status stays right of it.
        let left_end = self.with_font(
            ui,
            |f| f.caps,
            || {
                let t = ui.calc_text_size(RELEASE);
                let bp = [self.s(7.0), self.s(3.0)];
                let by = pos[1] + (h - t[1]) / 2.0 - bp[1];
                let dl = ui.get_window_draw_list();
                dl.add_rect([x, by], [x + t[0] + bp[0] * 2.0, by + t[1] + bp[1] * 2.0], pal().line)
                    .rounding(self.s(4.0))
                    .thickness(1.0)
                    .build();
                dl.add_text([x + bp[0], by + bp[1]], pal().label, RELEASE);
                x + t[0] + bp[0] * 2.0 - pos[0]
            },
        );
        let body_h = ui.text_line_height();

        // Connection on the right.
        let r = self.s(4.5);
        let (dot, status) = if self.connection_error.is_some() {
            (pal().bad, String::from("Not connected"))
        } else {
            let ms = header_ping(crate::hooks::nat::relay_ms(), self.data.response_time);
            let join = |parts: [Option<String>; 3]| parts.into_iter().flatten().collect::<Vec<_>>().join("  ·  ");
            let full = join([Some(String::from("Connected")), ms.clone(), crate::api::username()]);
            // A long name on a narrow screen: the name goes, the ping stays.
            let room = width - pad - r * 4.0 - left_end - self.s(16.0);
            if ui.calc_text_size(&full)[0] <= room {
                (pal().ok, full)
            } else {
                (pal().ok, join([Some(String::from("Connected")), ms, None]))
            }
        };
        let text_w = ui.calc_text_size(&status)[0];
        let x = width - pad - text_w;
        ui.get_window_draw_list().add_circle([pos[0] + x - r * 3.0, pos[1] + h / 2.0], r, dot).filled(true).build();
        ui.set_cursor_pos([x, (h - body_h) / 2.0]);
        ui.text_colored(pal().muted, status);
    }

    fn panel_nav(&mut self, ui: &Ui) {
        let pos = ui.window_pos();
        let size = ui.window_size();
        ui.get_window_draw_list()
            .add_line([pos[0] + size[0] - 1.0, pos[1]], [pos[0] + size[0] - 1.0, pos[1] + size[1]], pal().line)
            .build();
        let pad = self.s(12.0);
        let item_h = self.s(44.0);
        let pending = self.active_invites.len();
        let mut tab_focus = false;
        #[allow(clippy::cast_precision_loss)]
        for (i, tab) in Tab::shown().iter().copied().enumerate() {
            let top = pad + i as f32 * (item_h + self.s(4.0));
            ui.set_cursor_pos([pad, top]);
            let p = ui.cursor_screen_pos();
            let w = size[0] - pad * 2.0;
            if self.tab == tab && self.focus_step == 2 {
                ui.set_keyboard_focus_here();
            }
            if ui.invisible_button(format!("##fe-tab-{i}"), [w, item_h]) {
                self.tab = tab;
            }
            let focused = Self::nav_focused(ui);
            tab_focus |= focused;
            let hovered = ui.is_item_hovered() || focused;
            let selected = self.tab == tab;
            let dl = ui.get_window_draw_list();
            // As the launcher's side menu: the current one on its own ground with the accent
            // edge, the one under the mouse on a control's.
            if selected || hovered {
                dl.add_rect(p, [p[0] + w, p[1] + item_h], if selected { pal().selected } else { pal().surface })
                    .filled(true)
                    .rounding(self.s(8.0))
                    .build();
            }
            if selected {
                let inset = self.s(11.0);
                dl.add_rect([p[0], p[1] + inset], [p[0] + self.s(2.0), p[1] + item_h - inset], pal().accent)
                    .filled(true)
                    .rounding(self.s(1.0))
                    .build();
            }
            let label = tab.label();
            let color = if selected {
                pal().accent
            } else if hovered {
                pal().fg
            } else {
                pal().muted
            };
            // The tab's icon, then its name (the launcher's side menu has both).
            let icon = self.s(20.0);
            draw_icon(&dl, [p[0] + self.s(14.0), p[1] + (item_h - icon) / 2.0], icon, tab, color);
            // Through the same `dl`: imgui-rs allows one window draw list at a
            // time, and a second get_window_draw_list() here panics.
            self.with_font(
                ui,
                |f| f.strong,
                || {
                    let th = ui.calc_text_size(label)[1];
                    dl.add_text([p[0] + self.s(14.0) + icon + self.s(12.0), p[1] + (item_h - th) / 2.0], color, label);
                },
            );
            let badge = match tab {
                Tab::Invites => pending,
                Tab::Friends => self.data.requests_in.len(),
                Tab::Chat => self.chat.badge() as usize,
                _ => 0,
            };
            if badge > 0 {
                let n = badge.to_string();
                let ts = ui.calc_text_size(&n);
                let bw = ts[0] + self.s(12.0);
                let bh = ts[1] + self.s(4.0);
                let bx = p[0] + w - bw - self.s(10.0);
                let by = p[1] + (item_h - bh) / 2.0;
                dl.add_rect([bx, by], [bx + bw, by + bh], pal().accent).filled(true).rounding(bh / 2.0).build();
                dl.add_text([bx + self.s(6.0), by + self.s(2.0)], pal().on_accent, &n);
            }
            if focused {
                self.focus_ring(&dl, p, [p[0] + w, p[1] + item_h]);
            }
        }
        self.tab_has_focus = tab_focus;
    }

    fn panel_footer(&self, ui: &Ui, size: [f32; 2], h: f32) {
        let pos = ui.window_pos();
        let top = size[1] - h;
        ui.get_window_draw_list()
            .add_line([pos[0], pos[1] + top], [pos[0] + size[0], pos[1] + top], pal().line)
            .build();
        let line_h = ui.text_line_height() + self.s(4.0);
        ui.set_cursor_pos([self.s(24.0), top + (h - line_h) / 2.0]);
        self.key(ui, &overlay_key().0);
        ui.same_line();
        ui.text_colored(pal().muted, "or");
        ui.same_line();
        self.key(ui, "Esc");
        ui.same_line();
        ui.text_colored(pal().muted, "closes, as do");
        ui.same_line();
        self.key(ui, "View + Menu");
        ui.same_line();
        ui.text_colored(pal().muted, "or");
        ui.same_line();
        self.key(ui, "B");
        ui.same_line();
        ui.text_colored(pal().muted, "on a controller.");
    }

    fn pane_title(&self, ui: &Ui, title: &str, note: &str) {
        self.heading(ui, &title.to_uppercase());
        if !note.is_empty() {
            let _c = ui.push_style_color(StyleColor::Text, pal().muted);
            ui.text_wrapped(note);
        }
        ui.dummy([0.0, self.s(4.0)]);
    }

    /// The width left for a row or a field: the content region's, less a card's padding.
    fn avail_w(&self, ui: &Ui) -> f32 {
        ui.content_region_avail()[0] - card_inset()
    }

    /// A card (the launcher's: its `surface` ground, a 1 px edge, the title in Plex Sans
    /// Condensed): `title` (none if empty), then `body`, padded. Drawn behind the body once
    /// its height is known (the draw list split in two: the body on top, the card under it).
    fn card(&self, ui: &Ui, title: &str, body: impl FnOnce()) {
        let width = self.avail_w(ui);
        let local = ui.cursor_pos();
        let start = ui.cursor_screen_pos();
        let pad = self.s(18.0);
        // SAFETY: the current window's draw list, split and merged here, on the render thread;
        // nothing in a body splits it again (child windows and popups have their own).
        let dl = unsafe { imgui::sys::igGetWindowDrawList() };
        unsafe {
            imgui::sys::ImDrawList_ChannelsSplit(dl, 2);
            imgui::sys::ImDrawList_ChannelsSetCurrent(dl, 1);
        }
        let outer = card_inset();
        CARD_INSET.store((outer + pad).to_bits(), Ordering::Relaxed);
        ui.set_cursor_pos([local[0] + pad, local[1] + self.s(14.0)]);
        ui.group(|| {
            let _w = ui.push_text_wrap_pos_with_pos(local[0] + width - pad);
            if !title.is_empty() {
                self.with_font(ui, |f| f.title, || ui.text(title));
                ui.dummy([0.0, 0.0]);
            }
            body();
        });
        CARD_INSET.store(outer.to_bits(), Ordering::Relaxed);
        let bottom = ui.item_rect_max()[1] + self.s(14.0);
        unsafe { imgui::sys::ImDrawList_ChannelsSetCurrent(dl, 0) };
        {
            let dl = ui.get_window_draw_list();
            let end = [start[0] + width, bottom];
            dl.add_rect(start, end, pal().card).filled(true).rounding(self.s(8.0)).build();
            dl.add_rect(start, end, pal().card_line).rounding(self.s(8.0)).thickness(1.0).build();
        }
        unsafe { imgui::sys::ImDrawList_ChannelsMerge(dl) };
        ui.set_cursor_screen_pos([start[0], bottom + self.s(2.0)]);
        ui.dummy([0.0, 0.0]);
    }

    /// Muted text that wraps (a card's note, an empty list).
    fn note(&self, ui: &Ui, text: &str) {
        let _c = ui.push_style_color(StyleColor::Text, pal().muted);
        ui.text_wrapped(text);
    }

    /// An empty tab (the launcher's empty pages): the mark, a title and what to do, centred.
    fn empty(&self, ui: &Ui, title: &str, text: &str) {
        let width = self.avail_w(ui);
        let x = ui.cursor_pos()[0];
        ui.dummy([0.0, self.s(40.0)]);
        let mark = self.s(56.0);
        let at = ui.cursor_screen_pos();
        {
            let dl = ui.get_window_draw_list();
            draw_mark(&dl, [at[0] + (width - mark) / 2.0, at[1]], mark, false);
        }
        ui.dummy([0.0, mark + self.s(6.0)]);
        let title = title.to_uppercase();
        let tw = self.with_font(ui, |f| f.heading, || ui.calc_text_size(&title))[0];
        ui.set_cursor_pos([x + ((width - tw) / 2.0).max(0.0), ui.cursor_pos()[1]]);
        self.heading(ui, &title);
        // Centred line by line: imgui has no centred wrapping.
        let most = width.min(self.s(520.0));
        let mut line = String::new();
        let mut lines = Vec::new();
        for word in text.split_whitespace() {
            let next = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if !line.is_empty() && ui.calc_text_size(&next)[0] > most {
                lines.push(std::mem::replace(&mut line, word.to_string()));
            } else {
                line = next;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        for l in lines {
            let lw = ui.calc_text_size(&l)[0];
            ui.set_cursor_pos([x + ((width - lw) / 2.0).max(0.0), ui.cursor_pos()[1]]);
            ui.text_colored(pal().muted, l);
        }
    }

    /// A fact in a card: its name, muted, and its value beside it.
    fn fact(&self, ui: &Ui, label: &str, value: &str) {
        let x = ui.cursor_pos()[0];
        ui.text_colored(pal().muted, label);
        ui.same_line_with_pos(x + self.s(190.0));
        ui.text_wrapped(value);
    }

    /// A row in a list (the launcher's list items): a title and a muted detail line, a dot
    /// before them if given, and `action` (buttons `action_w` wide) on the right; the ground
    /// lights under the mouse.
    fn row(&self, ui: &Ui, dot: Option<[f32; 4]>, title: &str, detail: &str, action_w: f32, action: impl FnOnce()) {
        self.row_colored(ui, dot, title, detail, pal().muted, action_w, action);
    }

    /// [`Self::row`] with the detail line in `detail_color` (a warning).
    #[allow(clippy::too_many_arguments)]
    fn row_colored(&self, ui: &Ui, dot: Option<[f32; 4]>, title: &str, detail: &str, detail_color: [f32; 4], action_w: f32, action: impl FnOnce()) {
        self.row_tagged(ui, dot, title, None, detail, detail_color, action_w, action);
    }

    /// [`Self::row_colored`] with a tag after the title (a player's TESTER tag).
    #[allow(clippy::too_many_arguments)]
    fn row_tagged(&self, ui: &Ui, dot: Option<[f32; 4]>, title: &str, tag: Option<&str>, detail: &str, detail_color: [f32; 4], action_w: f32, action: impl FnOnce()) {
        let avail = self.avail_w(ui);
        let start = ui.cursor_screen_pos();
        let local = ui.cursor_pos();
        let pad = self.s(12.0);
        let line = ui.text_line_height();
        let h = line * 2.0 + self.s(22.0);
        // Scoped: `action` may draw too, and only one window draw list can
        // be held at a time.
        let text_x = {
            let dl = ui.get_window_draw_list();
            let end = [start[0] + avail, start[1] + h];
            if ui.is_window_hovered() && ui.is_mouse_hovering_rect(start, end) {
                dl.add_rect(start, end, pal().surface).filled(true).rounding(self.s(6.0)).build();
            }
            if let Some(color) = dot {
                let r = self.s(4.5);
                dl.add_circle([start[0] + pad + r, start[1] + h / 2.0], r, color).filled(true).build();
                pad + r * 2.0 + self.s(12.0)
            } else {
                pad
            }
        };
        ui.set_cursor_pos([local[0] + text_x, local[1] + self.s(10.0)]);
        self.with_font(ui, |f| f.strong, || ui.text(title));
        if let Some(tag) = tag {
            ui.same_line();
            self.tag(ui, tag, pal().accent, true);
        }
        ui.set_cursor_pos([local[0] + text_x, local[1] + self.s(12.0) + line]);
        ui.text_colored(detail_color, detail);
        if action_w > 0.0 {
            let button_h = line + self.s(18.0);
            ui.set_cursor_pos([local[0] + avail - pad - action_w, local[1] + (h - button_h) / 2.0]);
            action();
        }
        ui.set_cursor_pos([local[0], local[1] + h]);
        ui.dummy([0.0, 0.0]);
    }

    /// A button as the launcher's `Btn`: plain on a control with a 1 px edge, or primary in the
    /// accent.
    fn button(&self, ui: &Ui, label: &str, primary: bool) -> bool {
        let _edge = (
            ui.push_style_var(StyleVar::FrameBorderSize(1.0)),
            ui.push_style_color(StyleColor::Border, if primary { pal().accent } else { pal().line }),
        );
        let _colors = primary.then(|| {
            (
                ui.push_style_color(StyleColor::Button, pal().accent),
                ui.push_style_color(StyleColor::ButtonHovered, pal().accent_hover),
                ui.push_style_color(StyleColor::ButtonActive, pal().accent_hover),
                ui.push_style_color(StyleColor::Text, pal().on_accent),
            )
        });
        self.with_font(ui, |f| f.strong, || ui.button(label))
    }

    fn button_width(&self, ui: &Ui, label: &str) -> f32 {
        let visible = label.split("##").next().unwrap_or(label);
        self.with_font(ui, |f| f.strong, || ui.calc_text_size(visible))[0] + self.s(14.0) * 2.0
    }

    /// Buttons on a player's row, right-aligned; runs what was clicked.
    fn player_row(&self, ui: &Ui, section: &str, p: &community::Player, detail: &str, actions: &[RowAction]) {
        use community::FriendChange as C;
        // Block and Remove go in the row's ⋯ menu, which asks first; the rest are buttons.
        let more: Vec<RowAction> = actions.iter().copied().filter(|a| matches!(a, RowAction::Change(C::Block | C::Remove, _))).collect();
        let mut labels: Vec<(String, RowAction)> = actions
            .iter()
            .filter(|a| !matches!(a, RowAction::Change(C::Block | C::Remove, _)))
            .map(|a| {
                let text = match a {
                    RowAction::Invite => "Invite",
                    RowAction::Join => "Join",
                    RowAction::More => "...",
                    RowAction::Change(_, text) => text,
                };
                // Ids come from the server: hashed, so none can collide with ImGui's own
                // `##`/`###` markers or another button.
                (format!("{text}##fe-{section}-{:016x}-{text}", ui_id(&p.id)), *a)
            })
            .collect();
        let popup = format!("##fe-{section}-{:016x}-menu", ui_id(&p.id));
        if !more.is_empty() {
            // Last, at the row's right edge.
            labels.push((format!("...##fe-{section}-{:016x}-more", ui_id(&p.id)), RowAction::More));
        }
        let gap = self.s(8.0);
        #[allow(clippy::cast_precision_loss)]
        let w = labels.iter().map(|(l, _)| self.button_width(ui, l)).sum::<f32>() + gap * labels.len().saturating_sub(1) as f32;
        let dot = if p.online { pal().ok } else { pal().offline };
        // Someone with a friend's name from another server, who isn't them.
        let (detail, color) = match (&p.lookalike, p.name_status) {
            (Some(server), _) => (format!("Not your friend {} from {server}  ·  {detail}", p.name), pal().bad),
            (None, community::NameStatus::Conflict) => (format!("{detail}  ·  another player has this name on other servers"), pal().bad),
            _ => (detail.to_string(), pal().muted),
        };
        self.row_tagged(ui, Some(dot), &p.name, p.tester.then_some("TESTER"), &detail, color, w, || {
            for (n, (label, action)) in labels.iter().enumerate() {
                if n > 0 {
                    ui.same_line_with_spacing(0.0, gap);
                }
                if matches!(action, RowAction::More) {
                    if self.button(ui, label, false) {
                        *self.confirming.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        ui.open_popup(&popup);
                    }
                    if ui.is_item_hovered() {
                        ui.tooltip_text(format!("More for {}", p.name));
                    }
                    ui.popup(&popup, || self.more_menu(ui, p, &more));
                    continue;
                }
                let primary = matches!(action, RowAction::Change(community::FriendChange::Accept, _));
                if self.button(ui, label, primary) {
                    match action {
                        RowAction::Invite => community::invite(p.id.clone(), p.name.clone()),
                        RowAction::Join => community::join(p.id.clone(), p.name.clone()),
                        RowAction::More => {}
                        RowAction::Change(change, _) => community::change(*change, p.id.clone(), p.name.clone()),
                    }
                }
            }
        });
    }

    /// A row's ⋯ menu: Remove and Block, each asking first with what it does.
    fn more_menu(&self, ui: &Ui, p: &community::Player, more: &[RowAction]) {
        use community::FriendChange as C;
        let asking = self
            .confirming
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|(_, id)| *id == p.id)
            .map(|(c, _)| c);
        if let Some(change) = asking {
            let (title, text, yes) = if change == C::Block {
                (format!("Block {}?", p.name), BLOCK_MEANS, "Block")
            } else {
                (format!("Remove {} from your friends?", p.name), "You can ask them to be friends again later.", "Remove")
            };
            self.with_font(ui, |f| f.strong, || ui.text(title));
            ui.dummy([0.0, self.s(2.0)]);
            {
                let _w = ui.push_text_wrap_pos_with_pos(ui.cursor_pos()[0] + self.s(340.0));
                ui.text_colored(pal().muted, text);
            }
            ui.dummy([0.0, self.s(4.0)]);
            let _c = (
                ui.push_style_color(StyleColor::Button, pal().bad),
                ui.push_style_color(StyleColor::ButtonHovered, pal().bad),
                ui.push_style_color(StyleColor::Text, pal().on_bad),
            );
            if self.with_font(ui, |f| f.strong, || ui.button(format!("{yes}##fe-confirm"))) {
                community::change(change, p.id.clone(), p.name.clone());
                *self.confirming.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                ui.close_current_popup();
            }
            drop(_c);
            ui.same_line();
            if self.button(ui, "Cancel##fe-confirm-cancel", false) {
                *self.confirming.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                ui.close_current_popup();
            }
            return;
        }
        for action in more {
            let RowAction::Change(change, text) = action else { continue };
            let label = if *change == C::Remove { "Remove friend" } else { *text };
            let _c = (*change == C::Block).then(|| ui.push_style_color(StyleColor::Text, pal().bad));
            // The menu stays open: the question is asked in it. A plain selectable closed it
            // with the click, so Block and Remove asked nothing and did nothing (the gamebox,
            // 2026-11-06, at 720p).
            if ui.selectable_config(label).close_popups(false).build() {
                *self.confirming.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((*change, p.id.clone()));
            }
        }
    }

    /// Asks for our estimated pings to our room's players, every [`ROOM_PINGS_EVERY`] at most
    /// while a tab that shows them is open.
    fn ask_room_pings(&self) {
        let mut asked = self.room_pings_asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if asked.is_none_or(|at| at.elapsed() > ROOM_PINGS_EVERY) {
            *asked = Some(Instant::now());
            community::room_pings();
        }
    }

    /// `detail` and our estimated ping to `who`, when the server gave one.
    fn with_room_ping(&self, detail: &str, who: RowWho<'_>) -> String {
        match room_ping_of(&self.data.room_pings, self.data.room_pings_at, who, Instant::now()) {
            Some(ping) => format!("{detail}  ·  {ping}"),
            None => detail.to_string(),
        }
    }

    fn status(p: &community::Player) -> String {
        if p.online {
            p.activity.clone().unwrap_or_else(|| String::from("Online, in the menus"))
        } else {
            String::from("Offline")
        }
    }

    /// A child window drawn as a card (its ground, edge and padding), while the tokens live.
    fn boxed<'a>(&self, ui: &'a Ui) -> impl Sized + use<'a> {
        (
            ui.push_style_color(StyleColor::ChildBg, pal().card),
            ui.push_style_color(StyleColor::Border, pal().card_line),
            ui.push_style_var(StyleVar::ChildBorderSize(1.0)),
            ui.push_style_var(StyleVar::ChildRounding(self.s(8.0))),
            ui.push_style_var(StyleVar::WindowPadding([self.s(14.0), self.s(12.0)])),
        )
    }

    fn pane_friends(&self, ui: &Ui) {
        use community::FriendChange as C;
        // Friends in our room (match, else party) show our estimated ping to them; a friend in
        // another room shows none, as the server estimates only for the caller's own room.
        if self.data.friends.iter().any(|p| p.online) {
            self.ask_room_pings();
        }
        let note = if self.data.everyone_mode {
            "Everyone on this server can invite you. Find players to add friends."
        } else {
            "Only friends can invite you on this server. Find players to add friends."
        };
        self.pane_title(ui, "Friends", note);
        if !self.data.loaded {
            self.note(ui, "Loading friends...");
            return;
        }
        let join_offered = self.data.join_offered();
        let rename = if self.data.my_name_not_allowed {
            Some("The network's admins asked you to choose another name: this one breaks its rules.")
        } else if self.data.my_name_conflict {
            Some("Another player has your name on the servers that share friends with this one.")
        } else {
            None
        };
        if let Some(why) = rename {
            self.card(ui, "Choose another name", || {
                let _c = ui.push_style_color(StyleColor::Text, pal().bad);
                ui.text_wrapped(format!("{why} Give yourself a new one in {} (Settings, Servers and accounts, Rename).", setup_tool()));
            });
        }
        if !self.data.requests_in.is_empty() {
            self.card(ui, "Want to be your friend", || {
                for p in &self.data.requests_in {
                    self.player_row(
                        ui,
                        "in",
                        p,
                        &Self::status(p),
                        &[
                            RowAction::Change(C::Block, "Block"),
                            RowAction::Change(C::Decline, "Decline"),
                            RowAction::Change(C::Accept, "Accept"),
                        ],
                    );
                }
            });
        }
        let online = self.data.friends.iter().filter(|p| p.online).count();
        let title = if self.data.friends.is_empty() {
            String::from("Your friends")
        } else {
            format!("Your friends  ·  {online} online")
        };
        self.card(ui, &title, || {
            if self.data.friends.is_empty() {
                self.note(ui, "No friends yet. Open Find players, search for someone and add them.");
            }
            // Online first, as the launcher's Friends lists them.
            let mut friends: Vec<&community::Player> = self.data.friends.iter().collect();
            friends.sort_by_key(|p| !p.online);
            for p in friends {
                let mut actions = vec![RowAction::Change(C::Block, "Block"), RowAction::Change(C::Remove, "Remove")];
                if p.online {
                    actions.push(RowAction::Invite);
                }
                // Join: only someone in a party (hosting it or in it) or a public match, on a
                // server that offers it.
                if join_offered && Self::joinable(p) {
                    actions.push(RowAction::Join);
                }
                // In our room: our estimated ping to them.
                let detail = if p.online {
                    self.with_room_ping(&Self::status(p), RowWho::Name(&p.name))
                } else {
                    Self::status(p)
                };
                self.player_row(ui, "friend", p, &detail, &actions);
            }
        });
        if let Some(playing) = &self.data.playing {
            self.card(ui, "Playing on this server", || {
                if playing.is_empty() {
                    self.note(ui, "Nobody's in a match or a lobby right now.");
                }
                for m in &playing.matches {
                    ui.text(m.line());
                }
                let rest = server_api::playing::Playing {
                    matches: Vec::new(),
                    ..playing.clone()
                }
                .summary();
                if !rest.is_empty() {
                    ui.text_colored(pal().muted, rest);
                }
            });
        }
        if !self.data.elsewhere.is_empty() {
            self.card(ui, "On other servers", || {
                self.note(
                    ui,
                    &format!("To play together, one of you joins the other's server: {} lists them on its Play screen.", setup_tool()),
                );
                for (name, server) in &self.data.elsewhere {
                    self.row(ui, Some(pal().offline), name, &format!("on {server}"), 0.0, || {});
                }
            });
        }
        if !self.data.requests_out.is_empty() {
            self.card(ui, "Waiting for an answer", || {
                for p in &self.data.requests_out {
                    self.player_row(ui, "out", p, "Friend request sent", &[RowAction::Change(C::Decline, "Cancel")]);
                }
            });
        }
        if !self.data.blocked.is_empty() {
            self.card(ui, "Blocked", || {
                for p in &self.data.blocked {
                    self.player_row(ui, "blocked", p, "Can't see you or invite you", &[RowAction::Change(C::Unblock, "Unblock")]);
                }
            });
        }
    }

    fn pane_chat(&mut self, ui: &Ui) {
        use server_api::chat::Room;
        self.pane_title(
            ui,
            "Chat",
            "Everyone on the community network, your lobby, and your friends. Messages are kept for 7 days and the admins can read them. No links.",
        );
        let v = self.chat.clone();
        if !v.available {
            self.empty(
                ui,
                "No chat here",
                if v.why_not.is_empty() {
                    "Chat isn't open on this server (or is still starting)."
                } else {
                    &v.why_not
                },
            );
            return;
        }
        let direct_unread: u32 = v.unread.values().sum();
        // The rooms as the launcher's Chat has them: frequencies, the unread beside.
        let rooms = [
            (Room::Global, String::from("// GLOBAL"), 0),
            (Room::Lobby, String::from("// LOBBY"), 0),
            (Room::Direct, String::from("// MESSAGES"), direct_unread),
        ];
        let labels: Vec<(&str, u32)> = rooms.iter().map(|(_, l, n)| (l.as_str(), *n)).collect();
        let current = rooms.iter().position(|(r, ..)| *r == self.chat_room).unwrap_or(0);
        if let Some(i) = self.freqs(ui, "chat-room", &labels, current) {
            self.chat_room = rooms[i].0;
        }
        if v.read_only {
            self.edge_note(ui, pal().warn, "The network can't be reached right now: you can read, not send.");
        }
        ui.dummy([0.0, self.s(4.0)]);
        // The room under the log: what the line to write took last frame (a note under it, such
        // as the wait before posting again, makes it taller), at least a field's height. Guessed,
        // the log ran past the panel's bottom and its newest messages were cut off under it.
        let spacing = ui.clone_style().item_spacing[1];
        let input_h = self.chat_input_h.max(ui.frame_height() + spacing);
        let log_h = (ui.content_region_avail()[1] - input_h - spacing).max(self.s(120.0));
        match self.chat_room {
            Room::Global => {
                self.chat_log(ui, "global", &v.global, &[], &v, log_h);
                let note = (!v.may_post_global).then(|| v.global_wait.clone());
                self.chat_input(ui, Room::Global, "", "TX // GLOBAL", v.may_post_global && !v.read_only, note, &v);
            }
            Room::Lobby => {
                if v.lobby == 0 {
                    self.empty(ui, "Not in a lobby", "Join a lobby or a match: its players can talk here.");
                    return;
                }
                let events: Vec<chat::Joined> = v.lobby_events.iter().filter(|e| e.lobby == v.lobby).cloned().collect();
                self.chat_log(ui, "lobby", &v.lobby_messages, &events, &v, log_h);
                self.chat_input(ui, Room::Lobby, "", "TX // LOBBY", !v.read_only, None, &v);
            }
            Room::Direct => {
                // Conversations (and friends to start one with) beside the open one.
                let mut people: Vec<(String, String)> = v.direct.keys().map(|k| (k.clone(), v.names.get(k).cloned().unwrap_or_default())).collect();
                for (identity, name, _) in &v.friends {
                    if !people.iter().any(|(k, _)| k == identity) {
                        people.push((identity.clone(), name.clone()));
                    }
                }
                let _boxed = self.boxed(ui);
                ui.child_window("##fe-chat-people")
                    .size([self.s(190.0), log_h + input_h - self.s(8.0)])
                    .always_use_window_padding(true)
                    .build(|| {
                        if people.is_empty() {
                            let _c = ui.push_style_color(StyleColor::Text, pal().muted);
                            ui.text_wrapped("No friends to message yet. Add some in Find players.");
                        }
                        for (identity, name) in &people {
                            let unread = v.unread.get(identity).copied().unwrap_or(0);
                            let online = v.friends.iter().any(|(i, _, o)| i == identity && *o);
                            let label = match (unread, online) {
                                (0, true) => format!("● {name}"),
                                (0, false) => name.clone(),
                                (n, _) => format!("{name} ({n})"),
                            };
                            let chosen = self.chat_with.as_deref() == Some(identity.as_str());
                            if ui.selectable_config(format!("{label}##fe-chat-with-{:016x}", ui_id(identity))).selected(chosen).build() {
                                self.chat_with = Some(identity.clone());
                                chat::open_conversation(identity.clone());
                            }
                        }
                    });
                drop(_boxed);
                ui.same_line();
                ui.group(|| {
                    let Some(with) = self.chat_with.clone() else {
                        ui.text_colored(pal().muted, "Pick a friend.");
                        return;
                    };
                    let list = v.direct.get(&with).cloned().unwrap_or_default();
                    self.chat_log(ui, "direct", &list, &[], &v, log_h);
                    let tx = format!("TX // {}", v.names.get(&with).map_or("FRIEND", String::as_str).to_uppercase());
                    self.chat_input(ui, Room::Direct, &with, &tx, !v.read_only, None, &v);
                });
            }
        }
    }

    /// A room's messages, newest at the bottom (kept there while it's scrolled down), as the
    /// launcher's Chat shows them: the time in a gutter, the sender's square tile (a friend's
    /// edge green, the player's amber), their name and tags, a sender's lines together under one;
    /// who joined or left the lobby (`events`) as lines of their own. Right-click a name for more.
    fn chat_log(&self, ui: &Ui, id: &str, list: &[chat::Msg], events: &[chat::Joined], v: &chat::View, h: f32) {
        /// A sender's lines this close together show under one tile and name.
        const TOGETHER: i64 = 5 * 60;
        let _boxed = self.boxed(ui);
        // The log takes the wheel itself: inside the pane, imgui scrolled the pane (as on Friends),
        // never the log (the player, 2026-11-13: the wheel didn't reach it). Its own scrolling is
        // off (NO_SCROLL_WITH_MOUSE), so the wheel isn't applied twice where imgui does give it.
        ui.child_window(format!("##fe-chat-log-{id}"))
            .size([0.0, h])
            .always_use_window_padding(true)
            .flags(imgui::WindowFlags::NO_SCROLL_WITH_MOUSE)
            .build(|| {
                // The pointer inside the log's own rectangle: is_window_hovered says no while
                // another item is active, and the line to write below keeps the typing focus,
                // so it never did (the player, 2026-11-13: the wheel still didn't reach it).
                let (pos, size, mouse) = (ui.window_pos(), ui.window_size(), ui.io().mouse_pos);
                let over = mouse[0] >= pos[0] && mouse[0] < pos[0] + size[0] && mouse[1] >= pos[1] && mouse[1] < pos[1] + size[1];
                let wheel = if over { ui.io().mouse_wheel } else { 0.0 };
                if wheel != 0.0 {
                    // Three lines a notch, as imgui steps.
                    let step = ui.text_line_height_with_spacing() * 3.0;
                    ui.set_scroll_y((ui.scroll_y() - wheel * step).clamp(0.0, ui.scroll_max_y()));
                }
                // Kept at the newest while it's there, not while it's being scrolled up from there.
                let at_bottom = wheel <= 0.0 && ui.scroll_y() >= ui.scroll_max_y() - self.s(4.0);
                if list.is_empty() && events.is_empty() {
                    ui.text_colored(pal().muted, "No messages yet.");
                }
                let clock = hooks_config::clock::Clock::local();
                let gutter = self.with_font(ui, |f| f.caps, || ui.calc_text_size("00:00 pm"))[0];
                let tile = self.s(30.0);
                let gap = self.s(10.0);
                let text_x = gutter + gap + tile + gap;
                let right = ui.content_region_avail()[0];
                // Messages and joins in time order (a join after the messages of its second).
                let (mut i, mut j) = (0, 0);
                let mut last: Option<&chat::Msg> = None;
                while i < list.len() || j < events.len() {
                    let x0 = ui.cursor_pos()[0];
                    if j < events.len() && (i == list.len() || events[j].at < list[i].at) {
                        let e = &events[j];
                        j += 1;
                        let who = if e.mine { "You".to_string() } else { e.name.clone() };
                        let line = format!("> {who} {} the lobby", if e.joined { "joined" } else { "left" }).to_uppercase();
                        ui.dummy([0.0, self.s(2.0)]);
                        let y = ui.cursor_pos()[1];
                        self.with_font(
                            ui,
                            |f| f.caps,
                            || {
                                ui.text_colored(pal().label, clock.clock_time(e.at));
                                ui.set_cursor_pos([x0 + text_x, y]);
                                let _w = ui.push_text_wrap_pos_with_pos(x0 + right);
                                let _c = ui.push_style_color(StyleColor::Text, pal().label);
                                ui.text_wrapped(&line);
                            },
                        );
                        last = None;
                        continue;
                    }
                    let m = &list[i];
                    i += 1;
                    let friend = !m.mine && v.friends.iter().any(|(identity, ..)| *identity == m.from);
                    let together = last.is_some_and(|l| l.from == m.from && m.at - l.at <= TOGETHER);
                    last = Some(m);
                    if !together {
                        ui.dummy([0.0, self.s(4.0)]);
                    }
                    let top = ui.cursor_pos()[1];
                    let screen_top = ui.cursor_screen_pos()[1];
                    let screen_x = ui.cursor_screen_pos()[0];
                    // The edge down the line: the player's own (amber), or naming the player.
                    let edge = if m.mine {
                        Some(pal().me)
                    } else if m.mentions_me {
                        Some(pal().accent)
                    } else {
                        None
                    };
                    if !together {
                        // When, as the PC's clock shows it (the launcher's chat does the same).
                        self.with_font(
                            ui,
                            |f| f.caps,
                            || {
                                ui.set_cursor_pos([x0, top + self.s(3.0)]);
                                ui.text_colored(if m.mentions_me { pal().accent } else { pal().label }, clock.clock_time(m.at));
                            },
                        );
                        let dl = ui.get_window_draw_list();
                        let at = [screen_x + gutter + gap, screen_top];
                        dl.add_rect(at, [at[0] + tile, at[1] + tile], pal().surface).filled(true).build();
                        let tone = if m.mine {
                            Some(pal().me)
                        } else if friend {
                            Some(pal().accent)
                        } else {
                            None
                        };
                        if let Some(tone) = tone {
                            dl.add_rect(at, [at[0] + self.s(3.0), at[1] + tile], tone).filled(true).build();
                        }
                        let initial: String = m.from_name.chars().find(|c| c.is_alphanumeric()).map_or_else(|| "?".into(), |c| c.to_uppercase().collect());
                        self.with_font(
                            ui,
                            |f| f.title,
                            || {
                                let size = ui.calc_text_size(&initial);
                                let color = if m.mine { pal().me } else { pal().fg };
                                dl.add_text([at[0] + (tile - size[0]) / 2.0, at[1] + (tile - size[1]) / 2.0], color, &initial);
                            },
                        );
                    }
                    ui.set_cursor_pos([x0 + text_x, top]);
                    ui.group(|| {
                        let _w = ui.push_text_wrap_pos_with_pos(x0 + right);
                        if !together {
                            let name_color = if m.mine { pal().me } else { pal().fg };
                            self.with_font(ui, |f| f.strong, || ui.text_colored(name_color, if m.mine { "You" } else { &m.from_name }));
                            let popup = format!("##fe-chat-menu-{}", m.id);
                            if ui.is_item_hovered() && !m.server_name.is_empty() {
                                ui.tooltip_text(format!("On {}", m.server_name));
                            }
                            if ui.is_item_clicked_with_button(imgui::MouseButton::Right) {
                                ui.open_popup(&popup);
                            }
                            if friend {
                                ui.same_line();
                                self.tag(ui, "FRIEND", pal().accent, false);
                            }
                            if m.from_game {
                                ui.same_line();
                                self.tag(ui, "IN GAME", pal().label, true);
                            }
                            if m.tester {
                                ui.same_line();
                                self.tag(ui, "TESTER", pal().accent, true);
                            }
                            ui.popup(&popup, || {
                                if m.mine {
                                    if ui.menu_item("Delete") {
                                        chat::delete(m.id);
                                    }
                                    return;
                                }
                                // By their identity: a name alone may be another account's on this server.
                                if ui.menu_item("Add friend") {
                                    community::change_by_identity(community::FriendChange::Request, m.from.clone(), m.from_name.clone());
                                }
                                if ui.menu_item(format!("Block {}", m.from_name)) {
                                    community::change_by_identity(community::FriendChange::Block, m.from.clone(), m.from_name.clone());
                                }
                                if ui.menu_item("Report to the admins") {
                                    chat::report(m.id, m.from_name.clone());
                                }
                            });
                        }
                        let _c = ui.push_style_color(StyleColor::Text, pal().fg);
                        ui.text_wrapped(&m.body);
                    });
                    // A line of the same sender's ends where its text does; a first line, not above
                    // its tile. (The `together` bound was 0.0, the top of the screen: scrolled, a
                    // line above it has a negative y, and was moved down to the screen's top with
                    // everything after it, so the log grew by the scroll every frame and, kept at
                    // its bottom, chased it: the newest messages out of reach, the wheel no help.)
                    let bottom = if together {
                        ui.item_rect_max()[1]
                    } else {
                        ui.item_rect_max()[1].max(screen_top + tile)
                    };
                    if let Some(edge) = edge {
                        let dl = ui.get_window_draw_list();
                        dl.add_rect([screen_x - self.s(8.0), screen_top - self.s(2.0)], [screen_x - self.s(6.0), bottom + self.s(2.0)], edge)
                            .filled(true)
                            .build();
                    }
                    ui.set_cursor_screen_pos([screen_x, bottom + self.s(2.0)]);
                    ui.dummy([0.0, 0.0]);
                }
                if at_bottom {
                    ui.set_scroll_here_y_with_ratio(1.0);
                }
            });
    }

    /// A small tag in Plex Mono caps (FRIEND, IN GAME), inline; `boxed`: with an edge round it.
    fn tag(&self, ui: &Ui, text: &str, color: [f32; 4], boxed: bool) {
        self.with_font(
            ui,
            |f| f.caps,
            || {
                let size = ui.calc_text_size(text);
                let at = ui.cursor_screen_pos();
                let pad = self.s(4.0);
                // Level with the name beside it (the strong font is taller).
                let y = at[1] + (ui.text_line_height_with_spacing() - size[1]) / 2.0;
                let dl = ui.get_window_draw_list();
                if boxed {
                    dl.add_rect([at[0], y - self.s(1.0)], [at[0] + size[0] + pad * 2.0, y + size[1] + self.s(1.0)], pal().line)
                        .thickness(1.0)
                        .build();
                }
                dl.add_text([at[0] + if boxed { pad } else { 0.0 }, y], color, text);
                ui.dummy([size[0] + if boxed { pad * 2.0 } else { 0.0 }, size[1]]);
            },
        );
    }

    /// A note with a coloured edge on its left (the launcher's Chat notes: reconnecting, read only).
    fn edge_note(&self, ui: &Ui, color: [f32; 4], text: &str) {
        let at = ui.cursor_screen_pos();
        let x = ui.cursor_pos()[0];
        ui.set_cursor_pos([x + self.s(12.0), ui.cursor_pos()[1]]);
        ui.group(|| {
            let _c = ui.push_style_color(StyleColor::Text, color);
            ui.text_wrapped(text);
        });
        let bottom = ui.item_rect_max()[1];
        ui.get_window_draw_list().add_rect(at, [at[0] + self.s(3.0), bottom], color).filled(true).build();
    }

    /// The conversations as the launcher's Chat has them: frequencies side by side ("// GLOBAL"
    /// in Plex Mono caps), the current one underlined in the accent, an unread count beside a
    /// label. The one clicked (or pressed by keyboard or controller), if one was.
    fn freqs(&self, ui: &Ui, id: &str, labels: &[(&str, u32)], current: usize) -> Option<usize> {
        let pad_x = self.s(14.0);
        let h = ui.text_line_height() + self.s(16.0);
        let start = ui.cursor_screen_pos();
        let width = ui.content_region_avail()[0];
        let mut picked = None;
        let mut x = start[0];
        for (i, (label, unread)) in labels.iter().enumerate() {
            let count = (*unread > 0).then(|| unread.min(&99).to_string());
            let (text_w, count_w) = self.with_font(
                ui,
                |f| f.caps,
                || {
                    let gap = self.s(1.5);
                    let w: f32 = label.chars().map(|c| ui.calc_text_size(c.to_string())[0] + gap).sum();
                    (w, count.as_ref().map_or(0.0, |c| ui.calc_text_size(c)[0] + self.s(18.0)))
                },
            );
            let w = text_w + count_w + pad_x * 2.0;
            let at = [x, start[1]];
            ui.set_cursor_screen_pos(at);
            if ui.invisible_button(format!("##fe-freq-{id}-{i}"), [w, h]) {
                picked = Some(i);
            }
            let focused = Self::nav_focused(ui);
            let hovered = ui.is_item_hovered() || focused;
            let on = i == current;
            let dl = ui.get_window_draw_list();
            let color = if on || hovered { pal().fg } else { pal().muted };
            self.with_font(
                ui,
                |f| f.caps,
                || {
                    let y = at[1] + (h - ui.text_line_height()) / 2.0;
                    // "//" in the accent on the current one, as the launcher's.
                    let (slashes, rest) = label.split_at(label.find(' ').unwrap_or(0));
                    draw_spaced(ui, &dl, [at[0] + pad_x, y], if on { pal().accent } else { pal().label }, slashes, self.s(1.5));
                    let slash_w: f32 = slashes.chars().map(|c| ui.calc_text_size(c.to_string())[0] + self.s(1.5)).sum();
                    draw_spaced(ui, &dl, [at[0] + pad_x + slash_w, y], color, rest, self.s(1.5));
                    if let Some(c) = &count {
                        let cx = at[0] + pad_x + text_w + self.s(8.0);
                        let cw = ui.calc_text_size(c)[0] + self.s(10.0);
                        dl.add_rect([cx, y - self.s(1.0)], [cx + cw, y + ui.text_line_height() + self.s(1.0)], pal().accent)
                            .filled(true)
                            .build();
                        dl.add_text([cx + self.s(5.0), y], pal().on_accent, c);
                    }
                },
            );
            if on {
                dl.add_rect([at[0], at[1] + h - self.s(2.0)], [at[0] + w, at[1] + h], pal().accent).filled(true).build();
            }
            if focused {
                self.focus_ring(&dl, at, [at[0] + w, at[1] + h]);
            }
            x += w + self.s(2.0);
        }
        let dl = ui.get_window_draw_list();
        dl.add_rect([start[0], start[1] + h], [start[0] + width, start[1] + h + 1.0], pal().line)
            .filled(true)
            .build();
        ui.set_cursor_screen_pos([start[0], start[1] + h + self.s(6.0)]);
        ui.dummy([0.0, 0.0]);
        picked
    }

    /// The text box and Send, with why the last message wasn't sent.
    fn chat_input(&mut self, ui: &Ui, room: server_api::chat::Room, to: &str, tx: &str, allowed: bool, note: Option<String>, v: &chat::View) {
        let top = ui.cursor_pos()[1];
        let mut text = std::mem::take(&mut self.chat_text);
        let send_label = "Send##fe-chat-send";
        // "TX // LOBBY" before the field, in a block of its own (the launcher's line to write).
        self.with_font(
            ui,
            |f| f.caps,
            || {
                let at = ui.cursor_screen_pos();
                let gap = self.s(1.5);
                let w: f32 = tx.chars().map(|c| ui.calc_text_size(c.to_string())[0] + gap).sum::<f32>() + self.s(24.0);
                let h = ui.frame_height();
                let dl = ui.get_window_draw_list();
                dl.add_rect(at, [at[0] + w, at[1] + h], if allowed { pal().selected } else { pal().surface })
                    .filled(true)
                    .build();
                dl.add_rect(at, [at[0] + w, at[1] + h], pal().line).thickness(1.0).build();
                draw_spaced(
                    ui,
                    &dl,
                    [at[0] + self.s(12.0), at[1] + (h - ui.text_line_height()) / 2.0],
                    if allowed { pal().accent } else { pal().label },
                    tx,
                    gap,
                );
                ui.dummy([w, h]);
            },
        );
        ui.same_line_with_spacing(0.0, 0.0);
        let field_w = ui.content_region_avail()[0] - self.button_width(ui, send_label) - self.s(10.0);
        ui.set_next_item_width(field_w);
        if std::mem::take(&mut self.chat_refocus) {
            ui.set_keyboard_focus_here();
        }
        let entered = {
            let _d = (!allowed).then(|| ui.begin_disabled(true));
            ui.input_text("##fe-chat-input", &mut text).hint("Say something...").enter_returns_true(true).build()
        };
        ui.same_line();
        let clicked = {
            let _d = (!allowed || v.sending).then(|| ui.begin_disabled(true));
            self.button(ui, send_label, true)
        };
        if text.chars().count() > 500 {
            text = text.chars().take(500).collect();
        }
        if (entered || clicked) && allowed && !v.sending && !text.trim().is_empty() {
            chat::send(room, to.to_string(), text.trim().to_string());
            text.clear();
            self.chat_refocus = true;
        }
        self.chat_text = text;
        if let Some(why) = v.refused.as_ref().or(note.as_ref()) {
            self.edge_note(ui, pal().warn, why);
        }
        self.chat_input_h = ui.cursor_pos()[1] - top;
    }

    fn pane_players(&mut self, ui: &Ui) {
        use community::FriendChange as C;
        self.pane_title(ui, "Find players", "Search by name, or see who's online. Add friends, or block someone.");
        if !self.searched {
            self.searched = true;
            community::search(self.search_text.trim().to_string());
        }
        let mut text = std::mem::take(&mut self.search_text);
        let search_label = "Search##fe-search-go";
        let field_w = self.avail_w(ui) - self.button_width(ui, search_label) - self.s(10.0);
        ui.set_next_item_width(field_w);
        let entered = ui
            .input_text("##fe-search", &mut text)
            .hint("Name, or empty for everyone online")
            .enter_returns_true(true)
            .build();
        ui.same_line();
        if self.button(ui, search_label, true) || entered {
            community::search(text.trim().to_string());
        }
        text.truncate(32);
        self.search_text = text;
        ui.dummy([0.0, self.s(4.0)]);

        let Some((query, found)) = self.data.search.as_ref() else {
            self.note(ui, "Searching...");
            return;
        };
        if found.is_empty() {
            let text = match (query.is_empty(), self.data.everyone_mode) {
                (true, true) => String::from("No one else is online right now."),
                // A friends-only server shows only friends.
                (true, false) => String::from("None of your friends are online right now."),
                (false, _) => format!("No one called \"{query}\"."),
            };
            self.empty(ui, if query.is_empty() { "Nobody online" } else { "Nobody found" }, &text);
            return;
        }
        let title = if query.is_empty() {
            format!("Online now  ·  {}", found.len())
        } else {
            format!("Found  ·  {}", found.len())
        };
        let join_offered = self.data.join_offered();
        self.card(ui, &title, || {
            for p in found {
                let (detail, mut actions) = match p.relation {
                    community::Relation::Friend => (format!("Friend · {}", Self::status(p)), vec![]),
                    community::Relation::RequestSent => (String::from("Friend request sent"), vec![RowAction::Change(C::Decline, "Cancel")]),
                    community::Relation::RequestReceived => (String::from("Wants to be your friend"), vec![RowAction::Change(C::Accept, "Accept")]),
                    community::Relation::Blocked => (String::from("Blocked"), vec![RowAction::Change(C::Unblock, "Unblock")]),
                    community::Relation::None => (Self::status(p), vec![RowAction::Change(C::Block, "Block"), RowAction::Change(C::Request, "Add friend")]),
                };
                let detail = match (p.identity.is_empty(), p.name_status) {
                    (true, _) => format!("{detail}  ·  no identity"),
                    (false, community::NameStatus::Reserved) => format!("{detail}  ·  ID {} (name reserved)", p.identity),
                    (false, _) => format!("{detail}  ·  ID {}", p.identity),
                };
                let can_invite = p.online && (p.relation == community::Relation::Friend || (self.data.everyone_mode && p.relation == community::Relation::None));
                if can_invite {
                    actions.push(RowAction::Invite);
                    if join_offered && Self::joinable(p) {
                        actions.push(RowAction::Join);
                    }
                }
                self.player_row(ui, "found", p, &detail, &actions);
            }
        });
    }

    /// Whether to offer Join on `p`'s row: in a room a friend joins without an invitation, and
    /// not shown in red as someone else with a friend's name (Join takes no second click,
    /// unlike an invitation they'd have to accept).
    fn joinable(p: &community::Player) -> bool {
        p.joinable && p.lookalike.is_none() && !matches!(p.name_status, community::NameStatus::Conflict)
    }

    fn pane_invites(&mut self, ui: &Ui) {
        self.pane_title(ui, "Invites", "Accepting takes you straight into their match.");
        let auto = hooks_config::get().is_some_and(|c| c.auto_join_invite);
        let auto_note = if auto {
            "Joining invites automatically is on (AutoJoinInvite in uplay.toml)."
        } else {
            "Joining invites automatically is off (AutoJoinInvite in uplay.toml)."
        };
        if self.active_invites.is_empty() {
            self.empty(ui, "No invites", "When someone invites you, it shows up here and in the corner of the screen.");
            ui.dummy([0.0, self.s(10.0)]);
            let w = ui.calc_text_size(auto_note)[0];
            let x = ui.cursor_pos()[0] + ((self.avail_w(ui) - w) / 2.0).max(0.0);
            ui.set_cursor_pos([x, ui.cursor_pos()[1]]);
            ui.text_colored(pal().label, auto_note);
            return;
        }
        let mut accept = None;
        let mut decline = None;
        self.card(ui, "Waiting for you", || {
            for (i, invite) in self.active_invites.iter().enumerate() {
                let Some(sender) = invite.event.sender.as_ref() else {
                    continue;
                };
                let left = NOTIFICATION_TIMEOUT.saturating_sub(invite.received.elapsed()).as_secs();
                let detail = match self.data.activity_of(&sender.username) {
                    Some(a) => format!("{a}  ·  {left} s left"),
                    None => format!("{left} s left"),
                };
                let detail = match self.data.lookalike_of(&sender.username) {
                    Some(server) => format!("Not your friend {} from {server}  ·  {detail}", sender.username),
                    None => detail,
                };
                let accept_label = format!("Accept##fe-acc-{i}");
                let decline_label = format!("Decline##fe-dec-{i}");
                let w = self.button_width(ui, &accept_label) + self.button_width(ui, &decline_label) + self.s(10.0);
                self.row(ui, Some(pal().ok), &sender.username, &detail, w, || {
                    if self.button(ui, &decline_label, false) {
                        decline = Some(i);
                    }
                    ui.same_line();
                    if self.button(ui, &accept_label, true) {
                        accept = Some(i);
                    }
                });
            }
            ui.dummy([0.0, self.s(2.0)]);
            ui.text_colored(pal().label, auto_note);
        });
        if let Some(i) = accept {
            if let Some(sender) = self.active_invites[i].event.sender.clone() {
                let _ = self.tx.send(invite_accept_event(sender.id));
            }
            self.active_invites[i].clicked = true;
            self.invite_notification = None;
            self.ui_state = UiState::Hide;
            crate::game_state::overlay(false, "an invitation accepted");
        } else if let Some(i) = decline {
            self.active_invites.remove(i);
            self.invite_notification = None;
        }
    }

    /// The lobby's player counts, which the game only has while you're in a
    /// lobby (the fields live in its game session).
    fn pane_match(&self, ui: &Ui) {
        let min = unsafe { get_min_players_var().as_mut() };
        let max = unsafe { get_max_players_var().as_mut() };
        // Out of a lobby the fields can be there with nothing in them (-1, as the menus have
        // them): not a lobby's.
        let lobby = match (min, max) {
            (Some(min), Some(max)) if *min >= 1 && *max >= 1 => Some((min, max)),
            _ => None,
        };
        let Some((min, max)) = lobby else {
            self.pane_title(ui, "Match", "Pick a match to join, or start your own.");
            self.card(ui, "Your lobby", || {
                self.note(ui, "Host or join a lobby to set the players needed to start the match and the most players allowed in it.");
            });
            self.choose_match(ui);
            self.report_players(ui);
            return;
        };
        self.pane_title(ui, "Match", "Settings for the lobby you're in. Change them before the match starts.");
        self.card(ui, "Your lobby", || {
            let most = *max;
            self.stepper(ui, 0, "Players needed to start", "The match waits for this many players", min, 1, most.max(1));
            let least = (*min).max(1);
            self.stepper(ui, 1, "Most players", "Spies vs Mercs classic is 2 against 2, co-op is 2", max, least, 99);
            // Above the mode's own size some players' games can crash or freeze (more players
            // than it was made for); allowed all the same, as hosts use it, but said.
            if let Some(size) = crate::community::match_size().filter(|size| *max > *size) {
                let _c = ui.push_style_color(StyleColor::Text, pal().warn);
                ui.text_wrapped(format!("More than {size} players can crash or freeze the game for some players in this mode."));
            }
        });
        self.choose_match(ui);
        self.report_players(ui);
    }

    /// Report a player (the 0.5.0 plan's F5): who's in our match, or was in the last 30
    /// minutes, each with Report; the report asks why and what happened, then goes to the
    /// network's admins with the match.
    fn report_players(&self, ui: &Ui) {
        const REASONS: [(&str, &str); 4] = [("cheating", "Cheating"), ("griefing", "Griefing"), ("name", "Their name"), ("other", "Something else")];
        if !self.data.report_offered() {
            return;
        }
        let mut state = self.reporting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Asked as the tab shows, every 10 s at most.
        if state.1.is_none_or(|at| at.elapsed() > Duration::from_secs(10)) {
            state.1 = Some(Instant::now());
            community::match_players();
        }
        self.ask_room_pings();
        self.card(ui, "Report a player", || {
            if self.data.match_players.is_empty() {
                self.note(ui, "Players in your match, and in your matches of the last 30 minutes, show here to report to the admins.");
                return;
            }
            let label = "Report##fe-report";
            let w = self.button_width(ui, label);
            // Mute: their in-match chat lines aren't shown to you until the match ends (match_chat.rs).
            let mute_w = self.button_width(ui, "Unmute##fe-mute");
            let gap = ui.clone_style().item_spacing[0];
            for (id, name, now) in &self.data.match_players {
                let reported = self.data.reported.contains(id);
                let detail = match (reported, now) {
                    (true, _) => "Reported: the admins have it",
                    (false, true) => "In your match",
                    (false, false) => "In a match of yours lately",
                };
                let open = state.0.as_ref().is_some_and(|(o, ..)| o == id);
                let muted = crate::match_chat::is_muted(name);
                let detail = if muted && *now { "Muted: their chat lines are hidden until the match ends" } else { detail };
                // In our match now: our estimated ping to them.
                let detail = if *now { self.with_room_ping(detail, RowWho::Id(id)) } else { detail.to_string() };
                let report_w = if reported || open { 0.0 } else { w };
                let buttons_w = if *now { report_w + mute_w + if report_w > 0.0 { gap } else { 0.0 } } else { report_w };
                self.row_colored(ui, None, name, &detail, pal().muted, buttons_w, || {
                    if *now {
                        let mute = if muted { "Unmute" } else { "Mute" };
                        if self.button(ui, &format!("{mute}##fe-mute-{:016x}", ui_id(id)), false) {
                            crate::match_chat::set_muted(name, !muted);
                        }
                        if report_w > 0.0 {
                            ui.same_line();
                        }
                    }
                    if report_w > 0.0 && self.button(ui, &format!("Report##fe-report-{:016x}", ui_id(id)), false) {
                        state.0 = Some((id.clone(), name.clone(), 0, String::new()));
                    }
                });
                let Some((form_id, form_name, reason, text)) = state.0.as_mut().filter(|(o, ..)| o == id) else {
                    continue;
                };
                ui.text(format!("Why are you reporting {form_name}?"));
                // The choices' circles in the edge's colour: a control's ground is barely
                // there on a card.
                let _radio = (
                    ui.push_style_color(StyleColor::FrameBg, pal().line),
                    ui.push_style_color(StyleColor::FrameBgHovered, pal().surface_hover),
                );
                for (n, (_, shown)) in REASONS.iter().enumerate() {
                    if n > 0 {
                        ui.same_line();
                    }
                    ui.radio_button(format!("{shown}##fe-report-reason-{n}"), reason, n);
                }
                drop(_radio);
                ui.set_next_item_width(self.avail_w(ui));
                ui.input_text("##fe-report-text", text).hint("What happened (optional)").build();
                if text.chars().count() > 500 {
                    *text = text.chars().take(500).collect();
                }
                {
                    let _c = ui.push_style_color(StyleColor::Text, pal().muted);
                    ui.text_wrapped(
                        "The admins get your report with the match, the server's log of it, and this player's in-match chat lines your game showed lately. Reports are for the admins only; the player isn't told who reported them.",
                    );
                }
                let send = self.button(ui, "Send report##fe-report-send", true);
                ui.same_line();
                let cancel = self.button(ui, "Cancel##fe-report-cancel", false);
                if send {
                    community::report_player(form_id.clone(), form_name.clone(), REASONS[*reason].0, text.trim().to_string());
                }
                if send || cancel {
                    state.0 = None;
                }
                ui.dummy([0.0, self.s(6.0)]);
            }
        });
    }

    /// Choosing your match (the 0.5.0 plan's L2), on servers that offer it: a new public match
    /// of your own (quick match then skips every open one and you host), or one of the open
    /// public matches to join. For players avoiding someone who sits in a public lobby.
    fn choose_match(&self, ui: &Ui) {
        if !self.data.choose_offered() {
            return;
        }
        self.card(ui, "Choose your match", || {
            let pending = crate::community::new_match_pending();
            let new_label = if pending { "Cancel##fe-new-match" } else { "New match##fe-new-match" };
            let join_label = "Join##fe-room";
            let w = self.button_width(ui, new_label).max(self.button_width(ui, join_label));
            let (title, detail) = if pending {
                ("New match asked for", "Start matchmaking now: you host, skipping every open match")
            } else {
                ("Start a new match", "Quick match skips every open match and you host your own")
            };
            self.row(ui, None, title, detail, w, || {
                if self.button(ui, new_label, !pending) {
                    crate::community::new_match(!pending);
                }
            });
            let Some(playing) = &self.data.playing else {
                self.note(ui, "The server hasn't said what's open.");
                return;
            };
            let open: Vec<_> = playing.matches.iter().filter(|m| m.room != 0).collect();
            if open.is_empty() {
                // In line with the rows' text.
                let at = ui.cursor_pos();
                ui.set_cursor_pos([at[0] + self.s(12.0), at[1]]);
                self.note(ui, "No public matches are open right now.");
            }
            for m in open {
                let full = m.seats > 0 && m.players >= m.seats;
                // A match under way takes joiners mid-round (0.5.5's JIP); the server says so if
                // its host's game is turning players away.
                let detail = if full {
                    "Full"
                } else if m.started {
                    "Under way: you join mid-round"
                } else {
                    "Open"
                };
                let label = format!("Join##fe-room-{}", m.room);
                let dot = if m.started || full { pal().warn } else { pal().ok };
                self.row(ui, Some(dot), &m.line(), detail, w, || {
                    if !full && self.button(ui, &label, false) {
                        crate::community::join_room(m.room, m.mode_name().to_string());
                    }
                });
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn stepper(&self, ui: &Ui, i: usize, title: &str, detail: &str, value: &mut i32, lo: i32, hi: i32) {
        let minus = format!("-##fe-step-{i}-dn");
        let plus = format!("+##fe-step-{i}-up");
        let num_w = self.s(44.0);
        let bw = self.button_width(ui, &plus);
        let w = bw * 2.0 + num_w + self.s(20.0);
        self.row(ui, None, title, detail, w, || {
            if self.button(ui, &minus, false) && *value > lo {
                *value -= 1;
            }
            ui.same_line();
            let text = value.to_string();
            let tw = self.with_font(ui, |f| f.strong, || ui.calc_text_size(&text))[0];
            let cur = ui.cursor_pos();
            ui.set_cursor_pos([cur[0] + (num_w - tw) / 2.0, cur[1] + self.s(9.0)]);
            self.with_font(ui, |f| f.strong, || ui.text(&text));
            ui.set_cursor_pos([cur[0] + num_w + self.s(10.0), cur[1]]);
            if self.button(ui, &plus, false) && *value < hi {
                *value += 1;
            }
        });
    }

    fn pane_server(&mut self, ui: &Ui) {
        let host = hooks_config::get().and_then(|c| c.api_server.host_str().map(String::from)).unwrap_or_default();
        self.pane_title(ui, "Server", "The server you're playing on, and how the game reaches it.");
        let server = match &self.data.server {
            Some(info) if !info.revision.is_empty() => format!("{} {} ({})", info.name, info.version, info.revision),
            Some(info) => format!("{} {}", info.name, info.version),
            None => String::from("Not reported"),
        };
        let response = self.data.response_time.map_or_else(|| String::from("No answer"), |d| format!("{} ms", d.as_millis()));
        let relay = crate::hooks::nat::relay_ms().map_or_else(|| String::from("Not measured yet"), |ms| format!("{ms} ms"));
        let reach = crate::hooks::nat::status().unwrap_or_else(|| String::from("Not started yet"));
        self.card(ui, "Connection", || {
            // Whether it answers, as the header's dot says it.
            let (dot, state) = if self.connection_error.is_some() {
                (pal().bad, "Not connected")
            } else {
                (pal().ok, "Connected")
            };
            self.row(ui, Some(dot), &host, state, 0.0, || {});
            ui.dummy([0.0, self.s(2.0)]);
            self.fact(ui, "Server", &server);
            // An API call's time, the server's work in it: not a ping. The relay's round trip is
            // the game's own (nat.rs), to where its traffic goes when relayed.
            self.fact(ui, "Server response time", &response);
            self.fact(ui, "Ping to your relay", &relay);
            self.fact(ui, "Other players reach you", &reach);
            ui.dummy([0.0, self.s(2.0)]);
            self.note(ui, "The response time is how long the server takes to answer the overlay, its own work included. The relay's ping is your game's own round trip: quote that one when you report lag.");
        });
        let identity = if self.data.my_identity.is_empty() {
            String::from("Not linked")
        } else {
            self.data.my_identity.clone()
        };
        let mut clicked = false;
        let busy = self.relogin.is_some();
        self.card(ui, "You", || {
            self.fact(ui, "Signed in as", &crate::api::username().unwrap_or_else(|| String::from("Not signed in")));
            self.fact(ui, "Your identity", &identity);
            self.fact(ui, "Game add-on", &format!("{PRODUCT} {RELEASE}"));
            ui.dummy([0.0, self.s(4.0)]);
            let label = if busy { "Signing in...##fe-relogin" } else { "Sign in again##fe-relogin" };
            ui.disabled(busy, || clicked = self.button(ui, label, false));
        });
        if clicked && !busy {
            self.relogin = std::thread::Builder::new()
                .name(String::from("overlay-relogin"))
                .spawn(|| crate::api::runtime().map(|rt| rt.block_on(crate::api::relogin())).unwrap_or(false))
                .ok();
        }
    }

    // ---------- Beta mode (0.5.7) ----------

    /// Opens the panel on the Beta tab with a new bug report, for the bug in `room`, `round`.
    fn open_bug_form(&mut self, room: u32, round: u32) {
        if !crate::beta::on() {
            return;
        }
        self.bug = Some(BugForm {
            text: String::new(),
            category: 0,
            severity: 1,
            room,
            round,
            replay_at: crate::recording::elapsed().unwrap_or(0.0),
            focus: true,
        });
        if self.ui_state != UiState::Show {
            self.toggle();
            self.log_draw_state = true;
            crate::game_state::overlay(true, "bug report key");
        }
        // After `toggle`, which picks the tab with something to act on.
        self.tab = Tab::Beta;
        // The form's line takes the keyboard, not the pane's first control.
        self.focus_step = 0;
    }

    /// Once a frame, in beta mode: the beta's info now and then (the playtest's toast), a match
    /// that just ended to ask about, and the questions' end: answered (sent), run out, or the
    /// panel closed. A bug report goes with the panel (Esc closes both).
    fn poll_beta(&mut self) {
        if !crate::beta::on() {
            return;
        }
        let open = self.ui_state == UiState::Show;
        crate::beta::want_info(open && self.tab == Tab::Beta);
        if !open {
            self.bug = None;
        }
        if let Some((room, round, at)) = crate::beta::take_ask() {
            self.finish_rating(true);
            self.rating = Some(Rating {
                room,
                round,
                at,
                lag: None,
                hits: None,
                broke: None,
            });
        }
        let Some(r) = &self.rating else { return };
        let all = r.lag.is_some() && r.hits.is_some() && r.broke.is_some();
        // Answers are given in the panel: once it's closed, what was answered goes.
        let expired = r.at.elapsed() >= RATING_FOR && (!open || self.tab != Tab::Beta);
        if all || (!open && r.answered()) || expired {
            self.finish_rating(true);
        }
    }

    /// The quick questions are done: what was answered goes (`send`, and at least one answer),
    /// once; skipped, nothing does.
    fn finish_rating(&mut self, send: bool) {
        let Some(r) = self.rating.take() else { return };
        if !send || !r.answered() {
            return;
        }
        let pick = |options: &[(&str, &str)], at: Option<usize>| at.and_then(|i| options.get(i)).map_or_else(String::new, |(word, _)| (*word).to_string());
        crate::beta::send(server_api::misc::BetaReportRequest {
            kind: String::from("rating"),
            build: crate::beta::build(),
            room: r.room,
            round: r.round,
            lag: pick(&crate::beta::LAG, r.lag),
            hits: pick(&crate::beta::HITS, r.hits),
            broke: pick(&crate::beta::BROKE, r.broke),
            ..Default::default()
        });
    }

    /// The quick questions waiting while the panel is closed: a toast saying how to answer. It
    /// takes no input (the game keeps the mouse, keys and pad); the questions are on the Beta
    /// tab, with the mouse, keys or a controller.
    fn show_rating_toast(&self, ui: &Ui) {
        let Some(r) = &self.rating else { return };
        if self.ui_state == UiState::Show {
            return;
        }
        let Some(left) = RATING_FOR.checked_sub(r.at.elapsed()) else { return };
        let win = ui.io().display_size;
        let margin = self.s(20.0);
        let _p = ui.push_style_var(StyleVar::WindowPadding([self.s(18.0), self.s(14.0)]));
        // Bottom right: the top right is the invites' and notices' corner.
        ui.window("##fe-rating")
            .no_decoration()
            .no_inputs()
            .no_nav()
            .movable(false)
            .focus_on_appearing(false)
            .always_auto_resize(true)
            .size([self.s(400.0), 0.0], Condition::Always)
            .position([win[0] - margin, win[1] - margin], Condition::Always)
            .position_pivot([1.0, 1.0])
            .build(|| {
                self.heading(ui, "How was that match?");
                self.note(ui, "Three quick taps for the beta: lag, hits counted, anything broke.");
                self.key(ui, &overlay_key().0);
                ui.same_line();
                ui.text_colored(pal().muted, "or");
                ui.same_line();
                self.key(ui, "View + Menu");
                ui.same_line();
                ui.text_colored(pal().muted, format!("to answer  ·  {} s", left.as_secs()));
                let pos = ui.window_pos();
                let size = ui.window_size();
                let h = self.s(3.0);
                let progress = left.as_secs_f32() / RATING_FOR.as_secs_f32();
                ui.get_window_draw_list()
                    .add_rect(
                        [pos[0], pos[1] + size[1] - h],
                        [pos[0] + size[0] * progress.clamp(0.0, 1.0), pos[1] + size[1]],
                        pal().accent,
                    )
                    .filled(true)
                    .build();
            });
    }

    /// Radio buttons for one of `options` (their shown names), wrapping onto a new line where
    /// the next doesn't fit.
    fn choices(&self, ui: &Ui, id: &str, options: &[(&str, &str)], value: &mut usize) {
        // As the report's: the circles in the edge's colour.
        let _radio = (
            ui.push_style_color(StyleColor::FrameBg, pal().line),
            ui.push_style_color(StyleColor::FrameBgHovered, pal().surface_hover),
        );
        let style = ui.clone_style();
        let right = ui.cursor_screen_pos()[0] + self.avail_w(ui);
        for (n, (_, shown)) in options.iter().enumerate() {
            let w = ui.frame_height() + style.item_inner_spacing[0] + ui.calc_text_size(shown)[0];
            if n > 0 && ui.item_rect_max()[0] + style.item_spacing[0] + w <= right {
                ui.same_line();
            }
            ui.radio_button(format!("{shown}##fe-{id}-{n}"), value, n);
        }
    }

    /// The Beta tab (BP16): the beta and its build, the quick questions after a match, a bug
    /// report, the build's known issues and what to test, as the server says.
    fn pane_beta(&mut self, ui: &Ui) {
        let mode = crate::beta::mode().cloned().unwrap_or_default();
        self.pane_title(ui, "Beta", "You're playing a beta build. Thanks for testing it.");
        self.rating_card(ui);
        self.bug_card(ui);
        let info = crate::beta::info();
        let known = info.as_ref().and_then(|i| i.as_ref().ok()).filter(|i| i.beta);
        let mut report = false;
        let bug_open = self.bug.is_some();
        self.card(ui, "This beta", || {
            let name = known.map(|i| i.programme.as_str()).filter(|p| !p.is_empty()).unwrap_or(&mode.programme);
            self.fact(ui, "Beta", &hooks_config::text::clip(name, 60));
            self.fact(ui, "Build", &mode.build.to_string());
            if let Some(i) = known.filter(|i| i.build != 0 && i.build != mode.build) {
                let _c = ui.push_style_color(StyleColor::Text, pal().warn);
                ui.text_wrapped(format!("The server's notes are for build {}; this game has build {}.", i.build, mode.build));
            }
            if let Some(i) = known.filter(|i| i.playtest_now || i.playtest_at != 0) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
                let _c = ui.push_style_color(StyleColor::Text, pal().accent);
                ui.text_wrapped(crate::beta::playtest_line(i, now));
            }
            if !bug_open {
                ui.dummy([0.0, self.s(4.0)]);
                report = self.button(ui, "Report a bug##fe-bug-open", false);
                if let Some(key) = bug_key_name() {
                    ui.same_line();
                    ui.text_colored(pal().muted, "or press");
                    ui.same_line();
                    self.key(ui, &key);
                    ui.same_line();
                    ui.text_colored(pal().muted, "in the game");
                }
            }
        });
        if report {
            let (room, round) = crate::beta::where_now();
            self.open_bug_form(room, round);
        }
        match &info {
            None => {
                self.card(ui, "Known issues", || self.note(ui, "Asking the server..."));
            }
            Some(Err(why)) => {
                self.card(ui, "Known issues", || self.note(ui, &format!("Couldn't get the beta's notes. {why}")));
            }
            Some(Ok(i)) if !i.beta => {
                self.card(ui, "Known issues", || {
                    self.note(
                        ui,
                        "This server isn't the beta's test server, so it has no notes for it. The launcher picks the test server in beta mode.",
                    );
                });
            }
            Some(Ok(i)) => {
                self.card(ui, "Known issues", || {
                    if i.issues.is_empty() {
                        self.note(ui, "None known for this build.");
                    }
                    for (title, workaround) in &i.issues {
                        self.with_font(ui, |f| f.strong, || ui.text_wrapped(title));
                        if !workaround.is_empty() {
                            self.note(ui, &format!("Workaround: {workaround}"));
                        }
                        ui.dummy([0.0, self.s(4.0)]);
                    }
                });
                self.card(ui, "What to test", || {
                    if i.checklist.is_empty() {
                        self.note(ui, "Nothing in particular: play as you would.");
                    }
                    for line in &i.checklist {
                        ui.text_wrapped(format!("·  {line}"));
                    }
                    ui.dummy([0.0, self.s(4.0)]);
                    self.note(ui, "Tick what you tested in the launcher's Settings › Beta testing.");
                });
            }
        }
    }

    /// The quick questions after a match (BP15), on the Beta tab while they're asked.
    fn rating_card(&mut self, ui: &Ui) {
        let Some(mut r) = self.rating.take() else { return };
        let mut skip = false;
        let mut broke = false;
        self.card(ui, "How was that match?", || {
            let left = RATING_FOR.saturating_sub(r.at.elapsed()).as_secs();
            self.note(
                ui,
                &format!("Tap what fits; the answers go when all three are in, or when you close the panel. Skip sends nothing.  ·  {left} s"),
            );
            ui.dummy([0.0, self.s(2.0)]);
            let questions: [(&str, &[(&str, &str)], &mut Option<usize>); 3] = [
                ("Lag", &crate::beta::LAG, &mut r.lag),
                ("Hits counted", &crate::beta::HITS, &mut r.hits),
                ("Anything broke", &crate::beta::BROKE, &mut r.broke),
            ];
            for (q, (title, options, answer)) in questions.into_iter().enumerate() {
                let x = ui.cursor_pos()[0];
                let y = ui.cursor_pos()[1];
                ui.set_cursor_pos([x, y + self.s(9.0)]);
                ui.text_colored(pal().muted, title);
                ui.set_cursor_pos([x + self.s(170.0), y]);
                for (n, (_, shown)) in options.iter().enumerate() {
                    if n > 0 {
                        ui.same_line();
                    }
                    if self.button(ui, &format!("{shown}##fe-rate-{q}-{n}"), *answer == Some(n)) {
                        *answer = Some(n);
                        // "Yes, something broke": its bug report next.
                        broke |= q == 2 && n == 1;
                    }
                }
            }
            ui.dummy([0.0, self.s(4.0)]);
            skip = self.button(ui, "Skip##fe-rate-skip", false);
        });
        if skip {
            return;
        }
        let (room, round) = (r.room, r.round);
        self.rating = Some(r);
        if broke {
            self.finish_rating(true);
            self.open_bug_form(room, round);
        }
    }

    /// The bug report (BP13): one line, what it is and how bad; the rest goes with it.
    fn bug_card(&mut self, ui: &Ui) {
        let Some(mut form) = self.bug.take() else { return };
        let mut send = false;
        let mut cancel = false;
        let dx = Engine::detect().map_or("", Engine::name);
        self.card(ui, "Report a bug", || {
            ui.text("What happened?");
            ui.set_next_item_width(self.avail_w(ui));
            if std::mem::take(&mut form.focus) {
                ui.set_keyboard_focus_here();
            }
            ui.input_text("##fe-bug-text", &mut form.text).hint("One line (needed)").build();
            if form.text.chars().count() > crate::beta::MAX_BUG_TEXT {
                form.text = form.text.chars().take(crate::beta::MAX_BUG_TEXT).collect();
            }
            ui.dummy([0.0, self.s(2.0)]);
            ui.text("What is it?");
            self.choices(ui, "bug-category", &crate::beta::CATEGORIES, &mut form.category);
            ui.dummy([0.0, self.s(2.0)]);
            ui.text("How bad is it?");
            self.choices(ui, "bug-severity", &crate::beta::SEVERITIES, &mut form.severity);
            ui.dummy([0.0, self.s(2.0)]);
            let mut with = vec![format!("build {}", crate::beta::build())];
            if form.room != 0 {
                with.push(format!("room {}", form.room));
            }
            if form.round != 0 {
                with.push(format!("round {}", form.round));
            }
            if form.replay_at > 0.0 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let secs = form.replay_at as u64;
                with.push(format!("the recording's time ({}:{:02})", secs / 60, secs % 60));
            }
            if !dx.is_empty() {
                with.push(dx.to_uppercase());
            }
            self.note(ui, &format!("Sent with it: {}. The game isn't paused.", with.join(", ")));
            let ready = !form.text.trim().is_empty();
            ui.disabled(!ready, || send = self.button(ui, "Send##fe-bug-send", true));
            ui.same_line();
            cancel = self.button(ui, "Cancel##fe-bug-cancel", false);
        });
        if send && !form.text.trim().is_empty() {
            crate::beta::send(server_api::misc::BetaReportRequest {
                kind: String::from("bug"),
                build: crate::beta::build(),
                room: form.room,
                round: form.round,
                text: hooks_config::text::clip(&form.text, crate::beta::MAX_BUG_TEXT),
                category: crate::beta::CATEGORIES.get(form.category).map_or("other", |c| c.0).to_string(),
                severity: crate::beta::SEVERITIES.get(form.severity).map_or("medium", |c| c.0).to_string(),
                replay_at: form.replay_at,
                dx: dx.to_string(),
                ..Default::default()
            });
        } else if !cancel {
            self.bug = Some(form);
        }
    }

    /// The developer window (OverlayDebug = true in uplay.toml).
    fn show_debug(&mut self, ui: &Ui) {
        ui.window("Developer").always_auto_resize(true).build(|| {
            ui.input_text("username", &mut self.username).build();
            if ui.button("Friend Accepted Invite") {
                info!("Send friend invite accept for {}", self.username);
                let _ = self.tx.send(Event::FriendsGameInviteAccepted(self.username.clone()));
            }
            ui.same_line();
            if ui.button("Party Accepted Invite") {
                info!("Send party invite accept for {}", self.username);
                let _ = self.tx.send(Event::PartyGameInviteAccepted(self.username.clone()));
            }
        });
    }
}

fn get_game_settings() -> *mut i32 {
    let Some(netcore) = (unsafe { crate::hooks::NET_CORE_ADDR }).filter(|a| *a != 0) else {
        return std::ptr::null_mut();
    };
    // Checked (0.5.8): the net core's address is kept from its constructor and never cleared,
    // and the session it names can have gone. The two player counts (+0x1c, +0x20 of the
    // settings) must be there to read and write.
    let Some(game_session) = crate::dataversion::read::<usize>(netcore as usize + 0x5d0).filter(|s| *s != 0) else {
        return std::ptr::null_mut();
    };
    if !crate::dataversion::writable_range(game_session + 0x594 + 0x1c, 8) {
        return std::ptr::null_mut();
    }
    (game_session + 0x594) as *mut i32
}

pub(crate) fn get_max_players_var() -> *mut i32 {
    unsafe {
        let game_settings = get_game_settings();
        if game_settings.is_null() {
            return std::ptr::null_mut();
        }

        game_settings.byte_add(0x20)
    }
}

/// The lobby's "players needed to start" (null outside a lobby); `quickstart`'s test commands
/// set it too (the `test-commands` feature).
pub(crate) fn get_min_players_var() -> *mut i32 {
    unsafe {
        let game_settings = get_game_settings();
        if game_settings.is_null() {
            return std::ptr::null_mut();
        }

        game_settings.byte_add(0x1c)
    }
}

impl MyRenderLoop {
    /// Rasterises the fonts again at `scale` for a screen of another size.
    ///
    /// hudhook can't free a texture, so the old atlas stays in video memory;
    /// that's a few hundred KB each time the resolution changes.
    fn rebuild_fonts(&mut self, ctx: &mut imgui::Context, render_context: &mut dyn hudhook::RenderContext, scale: f32) {
        ctx.fonts().clear();
        let fonts = add_fonts(ctx, scale);
        let atlas = ctx.fonts();
        let texture = atlas.build_rgba32_texture();
        match render_context.load_texture(texture.data, texture.width, texture.height) {
            Ok(id) => {
                atlas.tex_id = id;
                self.fonts = Some(fonts);
                info!("Overlay fonts rebuilt for screen scale {scale:.2}");
                self.font_scale = scale;
            }
            Err(e) => {
                warn!("Couldn't upload the overlay's fonts for screen scale {scale:.2}: {e:?}");
                // Lay the old fonts out again so they match the texture that's
                // still bound; the same fonts and sizes pack the same way.
                atlas.clear();
                self.fonts = Some(add_fonts(ctx, self.font_scale));
                ctx.fonts().build_rgba32_texture();
                self.font_rebuild_failed = true;
            }
        }
    }
}

impl ImguiRenderLoop for MyRenderLoop {
    fn initialize(&mut self, ctx: &mut imgui::Context, _render_context: &mut dyn hudhook::RenderContext) {
        theme_colors(ctx.style_mut());
        // hudhook has set the screen's size and builds the atlas after this.
        self.s = screen_scale(ctx.io().display_size[1]);
        self.font_scale = font_scale_for(self.s);
        self.fonts = Some(add_fonts(ctx, self.font_scale));
        // Nothing to remember between games; don't write imgui.ini.
        ctx.set_ini_filename(None::<std::path::PathBuf>);
        // The panel works with the keyboard (arrows, Tab, Enter or Space) and a controller (the
        // d-pad, A, B; fed from XInput in `before_render`), as well as the mouse.
        let io = ctx.io_mut();
        io.config_flags |= imgui::ConfigFlags::NAV_ENABLE_KEYBOARD | imgui::ConfigFlags::NAV_ENABLE_GAMEPAD;
        io.backend_flags |= imgui::BackendFlags::HAS_GAMEPAD;
    }

    fn before_render(&mut self, ctx: &mut imgui::Context, render_context: &mut dyn hudhook::RenderContext) {
        // Another program came in front, or the game lost focus, with the panel open: it closes,
        // freeing the mouse and keys. Here, not in `render`: hudhook skips that while the window
        // is minimised (0x0), so a panel open at alt-tab stayed open, holding the game's input.
        let in_front = crate::overlay_input::game_in_front();
        let focus_lost = FOCUS_LOST.swap(false, Ordering::SeqCst);
        if (!in_front || focus_lost) && self.ui_state == UiState::Show {
            self.ui_state = UiState::Hide;
            crate::overlay_input::set_open(false);
            info!("Overlay closed (the game lost focus)");
        }
        // A minimised window (0x0) or one in the background keeps the fonts it has: alt-tab
        // shouldn't rebuild them twice.
        let height = ctx.io().display_size[1];
        if height > 0.0 && in_front {
            self.s = screen_scale(height);
            let font_scale = font_scale_for(self.s);
            if font_scale != self.font_scale && !self.font_rebuild_failed {
                self.rebuild_fonts(ctx, render_context, font_scale);
            }
        }
        if std::mem::take(&mut self.log_draw_state) {
            let [w, h] = ctx.io().display_size;
            info!(
                "Overlay drawn at {w}x{h}, scale {:.2}, fonts {:.2} (texture {}{})",
                self.s,
                self.font_scale,
                ctx.fonts().tex_id.id(),
                if self.font_rebuild_failed { ", rebuild failed" } else { "" }
            );
        }
        self.poll_pad(ctx, in_front);
        self.poll_nav_keys(ctx);
        ctx.io_mut().font_global_scale = self.s / self.font_scale;
        // The game hides the system's cursor in play: the overlay draws its own while open.
        ctx.io_mut().mouse_draw_cursor = self.ui_state == UiState::Show;
        theme_sizes(ctx.style_mut(), self.s);
    }

    fn render(&mut self, ui: &mut imgui::Ui) {
        let rendered = crate::catch_panic(|| {
            // A frame: the freeze watch's sign the game is alive.
            crate::crash::frame();
            #[cfg(all(feature = "test-commands", not(feature = "patch-free")))]
            crate::mouse_turn_fix::test::frame();
            self.poll_keys();
            if self.ui_state == UiState::Show {
                self.pad_actions();
            }
            crate::overlay_input::set_open(self.ui_state == UiState::Show);
            self.poll_invites();
            self.poll_relogin();
            self.poll_beta();
            self.data = community::snapshot();
            // What chat's panel shows is seen; read again while it's open.
            let chat_shown = (self.ui_state == UiState::Show && self.tab == Tab::Chat).then(|| (self.chat_room, self.chat_with.clone().unwrap_or_default()));
            chat::showing(chat_shown);
            if self.ui_state == UiState::Show {
                self.chat = chat::view();
            }

            if self.ui_state == UiState::Show {
                if self.last_refresh.elapsed() >= PANEL_REFRESH {
                    community::refresh();
                    self.last_refresh = Instant::now();
                }
                self.show_panel(ui);
                if hooks_config::get().is_some_and(|c| c.overlay_debug) {
                    self.show_debug(ui);
                }
                // SAFETY: a query of imgui's state, inside the frame.
                self.popup_was_open = unsafe { imgui::sys::igIsPopupOpen(std::ptr::null(), imgui::sys::ImGuiPopupFlags_AnyPopupId as i32) };
                self.text_was_active = ui.io().want_text_input;
            } else {
                self.popup_was_open = false;
                self.text_was_active = false;
            }
            self.show_error_banner(ui);
            self.show_invite_toast(ui);
            self.show_chat_toast(ui);
            self.show_maintenance(ui);
            self.start_initial_info();
            self.show_initial_info(ui);
            self.show_problem(ui);
            self.show_notice(ui);
            self.show_navigating(ui);
            self.show_rating_toast(ui);
        });
        if let Err(panic) = rendered {
            if !RENDER_PANIC_SAID.swap(true, Ordering::Relaxed) {
                tracing::error!("Overlay: the render callback panicked; skipped the rest of the frame: {panic}");
            }
        }
    }

    fn message_filter(&self, _io: &imgui::Io) -> hudhook::MessageFilter {
        // The panel takes the input; while the quick start takes the game through its menus, a
        // click or key would fight it, so the game doesn't get them either (Alt+F4 still quits);
        // nor the Esc that stopped it, until that's let go (overlay_input::stopping_esc).
        // The quick start's own Enter goes through (quickstart::send_enter).
        if crate::quickstart::LETTING_KEY_THROUGH.load(Ordering::SeqCst) {
            hudhook::MessageFilter::empty()
        } else if matches!(self.ui_state, UiState::Show) || crate::overlay_input::held_back() || crate::overlay_input::stopping_esc() {
            hudhook::MessageFilter::InputAll
        } else {
            hudhook::MessageFilter::empty()
        }
    }

    // hudhook hands each window message here later, on the render thread, after the game's own
    // window procedure has had it (or the message filter held it back). Nothing is handled a
    // second time here: replaying them through the default handler, as this once did, ran
    // Alt's menu loop, Alt+Space's system menu and minimise/move again, late and on the wrong
    // thread.
    fn on_wnd_proc(&self, hwnd: windows::Win32::Foundation::HWND, umsg: u32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) {
        if umsg == WM_ACTIVATEAPP && wparam.0 == 0 {
            FOCUS_LOST.store(true, Ordering::SeqCst);
        }
        // Esc stops the quick start's navigation (as `poll_keys` does from the keyboard's state):
        // the window's own key message, which only comes while the game has the keyboard, so it
        // works where Windows names no window in front (Wine without a window manager). Not a
        // repeat (bit 30), and not while the panel is open (Esc closes that).
        if umsg == WM_KEYDOWN && wparam.0 == usize::from(VK_ESCAPE.0) && crate::quickstart::navigating() {
            info!("Esc key message while navigating");
        }
        if umsg == WM_KEYDOWN && wparam.0 == usize::from(VK_ESCAPE.0) && lparam.0 & (1 << 30) == 0 && !matches!(self.ui_state, UiState::Show) && crate::quickstart::abort() {
            ESC_STOPPED.store(true, Ordering::SeqCst);
        }
        // The panel holds the keyboard back from the game, Alt+F4 with it: still the way to
        // quit. Alt held (bit 29) and not a repeat (bit 30); posted, so it reaches the window's
        // own thread as a close would.
        let alt = lparam.0 & (1 << 29) != 0;
        let repeat = lparam.0 & (1 << 30) != 0;
        if umsg == WM_SYSKEYDOWN && wparam.0 == usize::from(VK_RETURN.0) && alt && !repeat {
            alt_enter_warning();
        }
        if (matches!(self.ui_state, UiState::Show) || crate::quickstart::navigating()) && umsg == WM_SYSKEYDOWN && wparam.0 == usize::from(VK_F4.0) && alt && !repeat {
            unsafe {
                let _ = PostMessageW(
                    hwnd,
                    WM_SYSCOMMAND,
                    windows::Win32::Foundation::WPARAM(SC_CLOSE as usize),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
    }
}

/// Whether this run warned about Alt+Enter on DX9 ([`alt_enter_warning`]).
static ALT_ENTER_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The first Alt+Enter of a run on DX9: a warning that it can freeze the game. It isn't stopped:
/// the freeze isn't ours (reproduced on the Surface on 23 Nov 2026 with the overlay on and off),
/// it doesn't happen every time, and players who use it should keep it. With every thread logged,
/// the Surface's was a stall of about a minute inside Intel's DX9 driver during the window-mode
/// change's Reset (the main thread in `igdumdim32` from d3d9, seven threads busy compiling in
/// `igc32`, no Reset failing), after which the game carried on. Once a run, after the key, so a
/// player who never presses it never sees it.
fn alt_enter_warning() {
    if !matches!(Engine::detect(), Some(Engine::DX9)) || ALT_ENTER_WARNED.swap(true, Ordering::SeqCst) {
        return;
    }
    community::tell(
        "Alt+Enter on DirectX 9",
        "Switching between windowed and fullscreen with Alt+Enter can freeze the game on DirectX 9 for a minute or more while the graphics driver catches up. If it freezes, give it a couple of minutes before closing it. Playing on DirectX 11, or keeping your graphics driver up to date, helps.",
    );
}

fn init_hudhook<T: hudhook::Hooks + 'static>(invites: crossbeam_channel::Receiver<Result<Option<InviteEvent>, crate::api::Error>>) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel();
    EVENTS.get_or_init(|| Mutex::new(rx));
    crate::uplay_r1_loader::EVENT_SENDER.get_or_init(|| Mutex::new(tx.clone()));
    community::start();
    chat::start();
    crate::overlay_input::init();
    hudhook::Hudhook::builder()
        .with::<T>(MyRenderLoop {
            tx,
            username: String::from("ABCD"),
            ui_state: UiState::default(),
            tab: Tab::default(),
            f5_down: false,
            esc_down: false,
            invite_notification: None,
            new_invites: invites,
            active_invites: Vec::new(),
            connection_error: None,
            error_bottom: std::sync::atomic::AtomicU32::new(0),
            initial_popup: None,
            started: Instant::now(),
            fonts: None,
            s: 1.0,
            font_scale: 1.0,
            font_rebuild_failed: false,
            data: community::Snapshot::default(),
            local_notice: None,
            relogin: None,
            last_refresh: Instant::now(),
            search_text: String::new(),
            searched: false,
            confirming: std::sync::Mutex::new(None),
            reporting: std::sync::Mutex::new((None, None)),
            room_pings_asked: std::sync::Mutex::new(None),
            log_draw_state: false,
            chat: chat::View::default(),
            chat_room: server_api::chat::Room::Global,
            chat_with: None,
            chat_text: String::new(),
            chat_refocus: false,
            chat_input_h: 0.0,
            pad_held: 0,
            pad_pressed: 0,
            popup_was_open: false,
            text_was_active: false,
            focus_step: 0,
            tab_has_focus: false,
            enter_down: false,
            right_down: false,
            bug: None,
            rating: None,
            bug_down: false,
        })
        .with_hmodule(unsafe { GetModuleHandleA(PCSTR::null())?.into() })
        .build()
        .apply()
        .map_err(|e| anyhow::anyhow!("Error adding gui hook: {e:?}"))
}

fn init_dx9(invites: crossbeam_channel::Receiver<Result<Option<InviteEvent>, crate::api::Error>>) -> anyhow::Result<()> {
    init_hudhook::<hudhook::hooks::dx9::ImguiDx9Hooks>(invites)
}

fn init_dx11(invites: crossbeam_channel::Receiver<Result<Option<InviteEvent>, crate::api::Error>>) -> anyhow::Result<()> {
    // The hook needs a dummy device and swap chain, which some systems won't make (mpw,
    // 2026-10-18: 0x80004005); hudhook panics then, and a panic ends the game. Checked first,
    // a few times, so the game runs on without the overlay instead.
    let mut tries = 0;
    while let Err(e) = hudhook::hooks::dx11::check() {
        tries += 1;
        if tries == 3 {
            return Err(anyhow::anyhow!(
                "DirectX 11 wouldn't make the device the overlay hooks through ({e}): the game runs without the overlay"
            ));
        }
        warn!("Overlay: DirectX 11 wouldn't make the device the overlay hooks through ({e}); trying again in 5 s");
        std::thread::sleep(Duration::from_secs(5));
    }
    init_hudhook::<hudhook::hooks::dx11::ImguiDx11Hooks>(invites)
}

pub fn init(engine: Engine, invites: crossbeam_channel::Receiver<Result<Option<InviteEvent>, crate::api::Error>>) -> anyhow::Result<()> {
    // Other programs' overlays hook the same drawing (0.5.9's F9: RivaTuner/MSI Afterburner
    // clashes with ours unless its Detours hooking is on; shimo's game "just stops"). Crash and
    // freeze records name them too, and a silent end carries this line.
    let others = crate::crash::find_other_overlays();
    info!("{}{}", hooks_config::crash_log::OTHER_OVERLAYS_LINE, hooks_config::crash_log::other_overlays_text(others));
    match engine {
        Engine::DX9 => init_dx9(invites),
        Engine::DX11 => init_dx11(invites),
    }
}

/// The overlay's key (as the player chose it in the launcher; F5 unless they did): its name
/// and virtual-key code.
fn overlay_key() -> (String, u16) {
    let name = hooks_config::get().map_or_else(|| "F5".to_string(), |c| c.overlay_key.clone());
    let vk = hooks_config::overlay_key_code(&name);
    let name = hooks_config::OVERLAY_KEYS.iter().find(|(_, code)| *code == vk).map_or("F5", |(n, _)| n).to_string();
    (name, vk)
}

/// The bug report key's virtual-key code, in beta mode only (BP13): F9 unless the player chose
/// another (`BugKey`), never the overlay's own key.
fn bug_key() -> Option<u16> {
    if !crate::beta::on() {
        return None;
    }
    let cfg = hooks_config::get();
    let name = cfg.map_or("F9", |c| c.bug_key.as_str());
    hooks_config::bug_key_code(name, &overlay_key().0)
}

/// The bug report key's name, as the Beta tab shows it.
fn bug_key_name() -> Option<String> {
    let vk = bug_key()?;
    hooks_config::OVERLAY_KEYS.iter().find(|(_, code)| *code == vk).map(|(n, _)| (*n).to_string())
}

/// Whether the overlay key is a function key (laptops need Fn for those).
fn is_function_key() -> bool {
    let (name, _) = overlay_key();
    name.starts_with('F') && name.len() > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header says which ping it shows: the relay's once measured, the server's response
    /// time until then, nothing without either.
    #[test]
    fn the_headers_ping_says_what_it_is() {
        assert_eq!(header_ping(Some(32), Some(Duration::from_millis(120))).as_deref(), Some("relay 32 ms"));
        assert_eq!(header_ping(None, Some(Duration::from_millis(120))).as_deref(), Some("server 120 ms"));
        assert_eq!(header_ping(None, None), None);
    }

    /// A player's estimated ping shows as one, while fresh; an older server's 0 (or a player
    /// it couldn't estimate, or one not in our room) shows nothing.
    #[test]
    fn a_room_ping_is_an_estimate_or_nothing() {
        assert_eq!(room_ping_text(85).as_deref(), Some("ping about 85 ms"));
        assert_eq!(room_ping_text(0), None, "a server from before 0.5.9");
        let now = Instant::now();
        let pings = vec![(String::from("7"), String::from("Kiwi"), 85)];
        assert_eq!(room_ping_of(&pings, Some(now), RowWho::Id("7"), now).as_deref(), Some("ping about 85 ms"));
        assert_eq!(
            room_ping_of(&pings, Some(now), RowWho::Name("kiwi"), now).as_deref(),
            Some("ping about 85 ms"),
            "a friend, by name"
        );
        assert_eq!(room_ping_of(&pings, Some(now), RowWho::Id("8"), now), None, "not in our room, or not estimated");
        assert_eq!(room_ping_of(&pings, Some(now), RowWho::Name("7"), now), None, "an id isn't a name");
        assert_eq!(room_ping_of(&pings, None, RowWho::Id("7"), now), None, "never asked");
        assert_eq!(
            room_ping_of(&pings, Some(now), RowWho::Id("7"), now + ROOM_PINGS_FRESH + Duration::from_secs(1)),
            None,
            "stale"
        );
    }
}
