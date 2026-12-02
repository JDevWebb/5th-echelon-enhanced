//! Beta (`[Beta] MouseTurnPerSecond`, the launcher's Settings › Beta features): mouse turning
//! the same at any frame rate. Above 60 fps the game turns less for the same mouse movement,
//! so players cap their frame rate.
//!
//! What's known (notes: blacklist-re `notes/mouse-turn-fps.md`): every camera mode turns by
//! `input × speed × dt`, so it takes the look input as a rate per second, and the game caps the
//! mouse's at `500 × dt`. That cap only makes sense for a distance per frame, and nothing in
//! the look routine divides it by `dt`. So the mouse's turn per distance shrinks with the frame
//! time: 2.4 times less at 144 fps than at 60. Not traced: where the value is made. If that
//! divided by `dt` already, this would turn faster above 60 fps instead, which testers would
//! see at once; hence a beta.
//!
//! The fix: in the look routine's mouse branch, right after the game's clamp
//! (`hooks_addresses::mouse_turn`), the mouse's X (XMM1, already stored at `[esi+0x470]`) and
//! Y (XMM0, about to be stored at `[edi]`) are multiplied by `(1/60) / dt` (`dt` the float at
//! `[esi]`), held to [0.25, 8] (15 to 480 fps), and X is stored again. A `dt` of zero or less (or
//! not a number) leaves them as they were. Then the 10 bytes replaced are replayed: the x87
//! load last, as the code after it pops it. XMM2–XMM4 are free there. Controller input takes
//! the routine's other branch and never comes here.
//!
//! What the beta's logs say (0.5.8): the stub keeps the last frame's `dt` and counts its runs,
//! and a thread samples them 20 times a second while the mouse branch runs. Every few minutes
//! it logs the frame rate (median, 5th and 95th percentile), the factor applied, how often the
//! factor was held at its least or most, and how often the routine ran a second. 0.4.6–0.5.7's
//! logs had none of this, so a player saying "still sluggish at 240 Hz" couldn't be checked
//! against the frame rate the game actually ran at (review of 1 Dec 2026).
//!
//! Test clients (`test-commands`) also measure, for the Surface's check of the theory: the stub
//! adds up the mouse's X as the game made it (before the factor), and with `mouse-test` beside
//! the log the game's frames are held to the rate it names (`cap 30`; `cap 0` none), and each
//! second's runs, frame rate and sum are logged, with the own character's facing
//! (`pawn_switches`). The stub goes in there with the beta off too, its factor held at 1.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hooks_addresses::mouse_turn;
use tracing::info;
use tracing::warn;

/// Frames whose mouse turn was scaled since the game started (the stub counts them).
static SCALED: AtomicU32 = AtomicU32::new(0);

/// The constants the stub reads, in its own memory after the code; after them, what it writes:
/// the last frame's `dt` (`+12`, as the game had it), its runs (`+16`, every one, scaled or
/// not) and the sum of the mouse's X before the factor (`+20`, for test clients' measurements).
const DATA_AT: usize = 0x80;
const LAST_DT_AT: usize = 12;
const RUNS_AT: usize = 16;
const SUM_X_AT: usize = 20;
const DATA_LEN: usize = 24;
const ONE_SIXTIETH: f32 = 1.0 / 60.0;
const LEAST: f32 = 0.25;
const MOST: f32 = 8.0;

/// Assembles the stub at `stub` (its final address); `data` holds 1/60, the least and the most
/// factor, in that order, then the last `dt` and the runs; `counter` is the scaled frames' count.
#[allow(clippy::cast_possible_truncation)]
fn assemble(stub: u32, resume: u32, data: u32, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(96);
    code.extend_from_slice(&[0xF3, 0x0F, 0x10, 0x16]); // movss xmm2,[esi]        dt
    code.extend_from_slice(&[0xF3, 0x0F, 0x11, 0x15]); // movss [last dt],xmm2
    code.extend_from_slice(&(data + LAST_DT_AT as u32).to_le_bytes());
    code.extend_from_slice(&[0xFF, 0x05]); // inc dword [runs]
    code.extend_from_slice(&(data + RUNS_AT as u32).to_le_bytes());
    code.extend_from_slice(&[0xF3, 0x0F, 0x10, 0x2D]); // movss xmm5,[sum x]
    code.extend_from_slice(&(data + SUM_X_AT as u32).to_le_bytes());
    code.extend_from_slice(&[0xF3, 0x0F, 0x58, 0xE9]); // addss xmm5,xmm1
    code.extend_from_slice(&[0xF3, 0x0F, 0x11, 0x2D]); // movss [sum x],xmm5
    code.extend_from_slice(&(data + SUM_X_AT as u32).to_le_bytes());
    code.extend_from_slice(&[0x0F, 0x57, 0xDB]); // xorps xmm3,xmm3
    code.extend_from_slice(&[0x0F, 0x2F, 0xD3]); // comiss xmm2,xmm3
    code.extend_from_slice(&[0x76, 0x32]); // jbe replay (dt <= 0, or NaN)
    let scale = code.len();
    code.extend_from_slice(&[0xF3, 0x0F, 0x10, 0x25]); // movss xmm4,[1/60]
    code.extend_from_slice(&data.to_le_bytes());
    code.extend_from_slice(&[0xF3, 0x0F, 0x5E, 0xE2]); // divss xmm4,xmm2
    code.extend_from_slice(&[0xF3, 0x0F, 0x5F, 0x25]); // maxss xmm4,[least]
    code.extend_from_slice(&(data + 4).to_le_bytes());
    code.extend_from_slice(&[0xF3, 0x0F, 0x5D, 0x25]); // minss xmm4,[most]
    code.extend_from_slice(&(data + 8).to_le_bytes());
    code.extend_from_slice(&[0xF3, 0x0F, 0x59, 0xCC]); // mulss xmm1,xmm4         X
    code.extend_from_slice(&[0xF3, 0x0F, 0x59, 0xC4]); // mulss xmm0,xmm4         Y
    code.extend_from_slice(&[0xF3, 0x0F, 0x11, 0x8E, 0x70, 0x04, 0x00, 0x00]); // movss [esi+0x470],xmm1
    code.extend_from_slice(&[0xFF, 0x05]); // inc dword [counter]
    code.extend_from_slice(&counter.to_le_bytes());
    debug_assert_eq!(code.len() - scale, 0x32, "jbe's distance");
    // replay:
    code.extend_from_slice(&mouse_turn::ORIGINAL); // fld dword [esi+0x4b4] / movss [edi],xmm0
    code.push(0xE9); // jmp resume
    let rel = resume.wrapping_sub(stub + code.len() as u32 + 4);
    code.extend_from_slice(&rel.to_le_bytes());
    code
}

/// Installs the fix (`scale`; without it, a test client's measuring stub with the factor held at
/// 1). Safe to call once at startup; leaves an unrecognised build untouched.
#[allow(clippy::cast_possible_truncation)]
pub unsafe fn turn_per_second(scale: bool) {
    let Some(image) = crate::game_image() else {
        warn!("mouse-turn-fix (beta): the game's sections weren't found -> skipped");
        return;
    };
    let site = match mouse_turn::locate(&image) {
        Ok(site) => site,
        Err(what) => {
            warn!("mouse-turn-fix (beta): {what} -> skipped (unknown build?)");
            return;
        }
    };
    let Ok(alloc) = region::alloc(DATA_AT + DATA_LEN, region::Protection::READ_WRITE_EXECUTE) else {
        warn!("mouse-turn-fix (beta): couldn't allocate the stub -> skipped");
        return;
    };
    let stub = alloc.as_ptr::<u8>().cast_mut();
    let data = stub.add(DATA_AT);
    let (least, most) = if scale { (LEAST, MOST) } else { (1.0, 1.0) };
    for (i, value) in [ONE_SIXTIETH, least, most].into_iter().enumerate() {
        std::ptr::write_unaligned(data.add(i * 4).cast::<f32>(), value);
    }
    let body = assemble(stub as u32, site.resume as u32, data as u32, std::ptr::addr_of!(SCALED) as u32);
    std::ptr::copy_nonoverlapping(body.as_ptr(), stub, body.len());
    // The stub lives as long as the game.
    std::mem::forget(alloc);

    let stats = Stats {
        last_dt: data.add(LAST_DT_AT) as usize,
        runs: data.add(RUNS_AT) as usize,
        sum_x: data.add(SUM_X_AT) as usize,
        scale,
    };
    let stub = stub as usize;
    // Fusion Fix's DisableNegativeMouseAcceleration finds the clamp by `0F 28 C3 D9 86`, which
    // runs into the bytes this jump replaces: it NOPs the `movaps` (the 3 bytes before), and
    // then ours goes in (fusion_fix_first.rs).
    let before = site.patch - 3;
    let at_start: [u8; 3] = crate::fusion_fix_first::bytes_at(before);
    crate::fusion_fix_first::apply_after(
        "mouse-turn-fix (beta)",
        crate::fusion_fix_first::will_patch(&hooks_config::fusion_fix::MOUSE_ACCEL_KEYS),
        move || unsafe { crate::fusion_fix_first::bytes_at::<3>(before) } != at_start,
        move || unsafe { jump_to_stub(site, stub, stats) },
    );
}

/// Where the stub writes the last frame's `dt` and its runs (addresses in the game's process).
#[derive(Clone, Copy)]
struct Stats {
    last_dt: usize,
    runs: usize,
    #[cfg_attr(not(feature = "test-commands"), allow(dead_code))]
    sum_x: usize,
    scale: bool,
}

/// Puts the jump to the stub at `site`.
#[allow(clippy::cast_possible_truncation)]
unsafe fn jump_to_stub(site: mouse_turn::Site, stub: usize, stats: Stats) {
    let mut patch = [0x90u8; mouse_turn::ORIGINAL.len()];
    patch[0] = 0xE9;
    patch[1..5].copy_from_slice(&(stub as u32).wrapping_sub(site.patch as u32 + 5).to_le_bytes());
    if !crate::writemem(site.patch as *mut u8, &patch) {
        return;
    }
    if stats.scale {
        info!(
            "mouse-turn-fix (beta): the mouse turns as at 60 fps at any frame rate (look routine @ {:#010x}, stub {:#010x})",
            site.patch, stub as u32
        );
    } else {
        info!(
            "mouse-turn-fix: test: measuring only, the factor held at 1 (look routine @ {:#010x}, stub {:#010x})",
            site.patch, stub as u32
        );
    }
    #[cfg(feature = "test-commands")]
    let _ = std::thread::Builder::new().name("fe-mouse-test".into()).spawn(move || test::measure(stats));
    if !stats.scale {
        return;
    }
    let _ = std::thread::Builder::new().name("fe-mouse-turn".into()).spawn(move || sample(stats));
}

/// How often the thread looks, and how often it says what it saw.
const SAMPLE_EVERY: Duration = Duration::from_millis(50);
const FIRST_REPORT: Duration = Duration::from_secs(60);
const REPORT_EVERY: Duration = Duration::from_secs(300);

/// Samples the stub's last `dt` while it runs, and logs a summary now and then (and the first
/// time the mouse turns, as before 0.5.8).
fn sample(stats: Stats) {
    let read_dt = || unsafe { std::ptr::read_volatile(stats.last_dt as *const f32) };
    let read_runs = || unsafe { std::ptr::read_volatile(stats.runs as *const u32) };
    let mut window = Window::default();
    let mut said_scaling = false;
    let mut last_runs = read_runs();
    let started = std::time::Instant::now();
    let mut next_report = started + FIRST_REPORT;
    loop {
        std::thread::sleep(SAMPLE_EVERY);
        let runs = read_runs();
        let ran = runs.wrapping_sub(last_runs);
        last_runs = runs;
        if ran > 0 {
            window.add(read_dt(), ran, SAMPLE_EVERY);
            if !said_scaling {
                said_scaling = true;
                info!("mouse-turn-fix (beta): scaling the mouse's turn ({} frames so far)", SCALED.load(Ordering::Relaxed));
            }
        }
        if std::time::Instant::now() >= next_report {
            next_report += REPORT_EVERY;
            if let Some(line) = window.summary() {
                info!("mouse-turn-fix (beta): {line}");
            }
            window = Window::default();
        }
    }
}

/// What a report covers: the frame times sampled while the mouse branch ran, its runs, and how
/// long it ran for.
#[derive(Default)]
struct Window {
    dts: Vec<f32>,
    runs: u64,
    active: Duration,
}

impl Window {
    fn add(&mut self, dt: f32, runs: u32, over: Duration) {
        if dt.is_finite() && dt > 0.0 {
            self.dts.push(dt);
        }
        self.runs += u64::from(runs);
        self.active += over;
    }

    /// `None` with too few samples to say anything (under 2 s of turning).
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn summary(&self) -> Option<String> {
        if self.dts.len() < 40 {
            return None;
        }
        let mut fps: Vec<f32> = self.dts.iter().map(|dt| 1.0 / dt).collect();
        fps.sort_by(f32::total_cmp);
        let at = |p: f32| fps[((fps.len() - 1) as f32 * p).round() as usize];
        let factor = |f: f32| (f / 60.0).clamp(LEAST, MOST);
        let least = fps.iter().filter(|&&f| f / 60.0 <= LEAST).count();
        let most = fps.iter().filter(|&&f| f / 60.0 >= MOST).count();
        let pct = |n: usize| n as f32 * 100.0 / fps.len() as f32;
        let per_second = self.runs as f32 / self.active.as_secs_f32();
        Some(format!(
            "{:.0} s of mouse turning: {:.0} fps (5% {:.0}, 95% {:.0}), factor {:.2} ({:.2}..{:.2}), held at the least {:.0}% and the most {:.0}%, the look routine ran {:.0} times a second ({} samples)",
            self.active.as_secs_f32(),
            at(0.5),
            at(0.05),
            at(0.95),
            factor(at(0.5)),
            factor(at(0.05)),
            factor(at(0.95)),
            pct(least),
            pct(most),
            per_second,
            fps.len(),
        ))
    }
}

/// Test clients' measurements (see the module's head).
#[cfg(feature = "test-commands")]
pub mod test {
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use tracing::info;

    use super::Stats;

    /// The frame cap (frames a second; 0 none) and whether `mouse-test` is there.
    static CAP: AtomicU32 = AtomicU32::new(0);
    /// Frames the overlay drew (the game's real frame rate, beside the look routine's `dt`).
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Whether the measurements are on (`pawn_switches` logs the facing then).
    pub fn on() -> bool {
        ON.load(Ordering::Relaxed)
    }

    fn file() -> Option<std::path::PathBuf> {
        crate::LOG_PATH.get().and_then(|p| p.parent()).map(|d| d.join("mouse-test"))
    }

    /// Reads `mouse-test` each second, and logs each second's runs, frame rate and sum of X.
    pub(super) fn measure(stats: Stats) {
        let read = |at: usize| unsafe { std::ptr::read_volatile(at as *const u32) };
        let read_f = |at: usize| unsafe { std::ptr::read_volatile(at as *const f32) };
        let (mut runs, mut sum, mut at, mut frames) = (read(stats.runs), read_f(stats.sum_x), Instant::now(), FRAMES.load(Ordering::Relaxed));
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let text = file().and_then(|f| std::fs::read_to_string(f).ok());
            ON.store(text.is_some(), Ordering::Relaxed);
            let cap = text
                .as_deref()
                .and_then(|t| t.lines().find_map(|l| l.trim().strip_prefix("cap ")?.trim().parse::<u32>().ok()))
                .unwrap_or(0);
            if CAP.swap(cap, Ordering::Relaxed) != cap {
                info!("Mouse test: frames held to {cap} a second (0: not held)");
            }
            let (r, s, now, f) = (read(stats.runs), read_f(stats.sum_x), Instant::now(), FRAMES.load(Ordering::Relaxed));
            if text.is_some() {
                let secs = now.duration_since(at).as_secs_f32();
                let dt = read_f(stats.last_dt);
                info!(
                    "Mouse test: {:.2} s: {:.1} frames a second drawn, {} runs ({:.1} a second), last dt {:.5} ({:.1} fps), mouse X {:.3} before the factor, scaling {}",
                    secs,
                    f.wrapping_sub(frames) as f32 / secs,
                    r.wrapping_sub(runs),
                    r.wrapping_sub(runs) as f32 / secs,
                    dt,
                    1.0 / dt,
                    s - sum,
                    stats.scale
                );
            }
            (runs, sum, at, frames) = (r, s, now, f);
        }
    }

    /// The overlay drew a frame: held to the cap, if one is set (sleeps, then spins the last
    /// 2 ms, for an even rate).
    pub fn frame() {
        FRAMES.fetch_add(1, Ordering::Relaxed);
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let cap = CAP.load(Ordering::Relaxed);
        let Ok(mut last) = LAST.lock() else { return };
        if cap > 0 {
            if let Some(prev) = *last {
                let due = prev + Duration::from_secs_f64(1.0 / f64::from(cap));
                let now = Instant::now();
                if due > now + Duration::from_millis(2) {
                    std::thread::sleep(due - now - Duration::from_millis(2));
                }
                while Instant::now() < due {
                    std::hint::spin_loop();
                }
            }
        }
        *last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_scales_then_replays_and_returns() {
        // DX11: back to 0xd8e31f.
        let (stub, data, counter) = (0x1000_0000, 0x1000_0060, 0x2000_0000);
        let code = assemble(stub, 0xd8e31f, data, counter);
        let word = |at: usize| u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
        assert_eq!(&code[..8], &[0xF3, 0x0F, 0x10, 0x16, 0xF3, 0x0F, 0x11, 0x15]);
        assert_eq!(word(8), data + 12, "last dt");
        assert_eq!(&code[12..14], &[0xFF, 0x05]);
        assert_eq!(word(14), data + 16, "runs");
        assert_eq!(&code[18..22], &[0xF3, 0x0F, 0x10, 0x2D]);
        assert_eq!(word(22), data + 20, "sum of X");
        assert_eq!(&code[26..34], &[0xF3, 0x0F, 0x58, 0xE9, 0xF3, 0x0F, 0x11, 0x2D]);
        assert_eq!(word(34), data + 20, "sum of X");
        assert_eq!(&code[38..46], &[0x0F, 0x57, 0xDB, 0x0F, 0x2F, 0xD3, 0x76, 0x32]);
        assert_eq!(word(50), data, "1/60");
        assert_eq!(word(62), data + 4, "least");
        assert_eq!(word(70), data + 8, "most");
        assert_eq!(word(92), counter);
        // jbe lands on the replay, which is the original 10 bytes.
        assert_eq!(&code[46 + 0x32..46 + 0x32 + 10], &mouse_turn::ORIGINAL);
        let jmp = 46 + 0x32 + 10;
        assert_eq!(code[jmp], 0xE9);
        assert_eq!((stub + jmp as u32 + 5).wrapping_add(word(jmp + 1)), 0xd8e31f, "back after the bytes replaced");
        assert!(code.len() <= DATA_AT, "the code stays clear of its data");
    }

    /// The stub itself, run on a stand-in for the look routine's object (32-bit only: the
    /// game's, and CI's hooks tests): it's called with ESI and EDI and the mouse's X and Y in
    /// XMM1 and XMM0 as the game has them, and jumps on to a landing that pops the x87 load it
    /// replays (as the game's next instruction does) and returns.
    #[cfg(target_arch = "x86")]
    #[test]
    fn the_stub_scales_the_mouse_by_the_frame_time() {
        unsafe fn run(dt: f32, x: f32, y: f32) -> (f32, f32, f32, f32, u32, f32, u32, f32) {
            let alloc = region::alloc(0x200, region::Protection::READ_WRITE_EXECUTE).unwrap();
            let base = alloc.as_ptr::<u8>().cast_mut();
            let (stub, data, landing, counter) = (base, base.add(DATA_AT), base.add(0x100), base.add(0x110));
            for (i, value) in [ONE_SIXTIETH, LEAST, MOST].into_iter().enumerate() {
                std::ptr::write_unaligned(data.add(i * 4).cast::<f32>(), value);
            }
            // fstp st(0); ret
            std::ptr::copy_nonoverlapping([0xDD, 0xD8, 0xC3].as_ptr(), landing, 3);
            std::ptr::write_unaligned(counter.cast::<u32>(), 0);
            let code = assemble(stub as u32, landing as u32, data as u32, counter as u32);
            std::ptr::copy_nonoverlapping(code.as_ptr(), stub, code.len());

            let mut object = vec![0u8; 0x500];
            let this = object.as_mut_ptr();
            std::ptr::write_unaligned(this.cast::<f32>(), dt);
            std::ptr::write_unaligned(this.add(0x470).cast::<f32>(), x);
            std::ptr::write_unaligned(this.add(0x4b4).cast::<f32>(), 1.0);
            let (mut x_out, mut y_out) = (x, y);
            std::arch::asm!(
                "push esi",
                "mov esi, {this}",
                "call {stub}",
                "pop esi",
                this = in(reg) this as usize,
                stub = in(reg) stub as usize,
                in("edi") this as usize + 0x474,
                inout("xmm0") y_out,
                inout("xmm1") x_out,
                out("xmm2") _,
                out("xmm3") _,
                out("xmm4") _,
            );
            let stored_x = std::ptr::read_unaligned(this.add(0x470).cast::<f32>());
            let stored_y = std::ptr::read_unaligned(this.add(0x474).cast::<f32>());
            let frames = std::ptr::read_unaligned(counter.cast::<u32>());
            let last_dt = std::ptr::read_unaligned(data.add(LAST_DT_AT).cast::<f32>());
            let runs = std::ptr::read_unaligned(data.add(RUNS_AT).cast::<u32>());
            let sum_x = std::ptr::read_unaligned(data.add(SUM_X_AT).cast::<f32>());
            (x_out, y_out, stored_x, stored_y, frames, last_dt, runs, sum_x)
        }
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        unsafe {
            // 120 fps: each frame's mouse distance is half 60's, so it's doubled: (1/60) / (1/120).
            let (x, y, sx, sy, n, dt, runs, sum_x) = run(1.0 / 120.0, 3.0, -1.5);
            assert!(close(x, 6.0) && close(y, -3.0) && close(sx, 6.0) && close(sy, -3.0) && n == 1, "{x} {y} {sx} {sy} {n}");
            assert!(close(dt, 1.0 / 120.0) && runs == 1 && close(sum_x, 3.0), "kept for the logs: {dt} {runs} {sum_x}");
            // 60 fps: as it was.
            let (x, y, sx, sy, ..) = run(1.0 / 60.0, 3.0, -1.5);
            assert!(close(x, 3.0) && close(y, -1.5) && close(sx, 3.0) && close(sy, -1.5), "{x} {y} {sx} {sy}");
            // Held to 8 above 480 fps, and to 0.25 below 15.
            let (x, ..) = run(1.0 / 1000.0, 1.0, 0.0);
            assert!(close(x, 8.0), "{x}");
            let (x, ..) = run(1.0, 1.0, 0.0);
            assert!(close(x, 0.25), "{x}");
            // No frame time: left alone, not counted.
            let (x, y, sx, sy, n, _, runs, _) = run(0.0, 3.0, -1.5);
            assert!(close(x, 3.0) && close(y, -1.5) && close(sx, 3.0) && close(sy, -1.5) && n == 0, "{x} {y} {sx} {sy} {n}");
            assert_eq!(runs, 1, "a run is counted, scaled or not");
            let (x, _, _, _, n, ..) = run(f32::NAN, 3.0, 0.0);
            assert!(close(x, 3.0) && n == 0, "NaN frame time: {x} {n}");
        }
    }

    #[test]
    fn summary_says_the_frame_rate_and_factor() {
        let mut w = Window::default();
        assert!(w.summary().is_none(), "nothing sampled");
        for i in 0..100 {
            // 90 at 240 fps, 10 at 60.
            w.add(if i < 90 { 1.0 / 240.0 } else { 1.0 / 60.0 }, 12, SAMPLE_EVERY);
        }
        w.add(0.0, 1, SAMPLE_EVERY);
        let line = w.summary().unwrap();
        assert!(line.starts_with("5 s of mouse turning: 240 fps (5% 60, 95% 240), factor 4.00 (1.00..4.00)"), "{line}");
        assert!(line.contains("held at the least 0% and the most 0%") && line.contains("(100 samples)"), "{line}");
        let mut fast = Window::default();
        for _ in 0..40 {
            fast.add(1.0 / 1000.0, 1, SAMPLE_EVERY);
        }
        assert!(fast.summary().unwrap().contains("the most 100%"));
    }
}
