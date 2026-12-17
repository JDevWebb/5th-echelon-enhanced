//! Timing in simulation seconds. Independent of the renderer, wall clock and input device.

use std::collections::VecDeque;

const STEP: f32 = 1.0 / 60.0;
const COUNT: u32 = 36;
pub(super) const SLOTS: usize = COUNT as usize;
const WINDOW: f64 = (COUNT - 1) as f64 / 60.0;

/// With the velocity reset on entry, the game advances by gain * error * dt².
/// Match the displacement per second at 60 Hz. The game's own spring still
/// computes the turn, including its target, sign and limits.
pub(super) fn spring_dt(dt: f32) -> f32 {
    if (0.001..STEP).contains(&dt) {
        (dt / 60.0).sqrt()
    } else {
        dt
    }
}

#[derive(Clone, Copy)]
struct Sample {
    time: f64,
    xy: [f32; 2],
}

/// Only the local sprint's consecutive samples. Retain one point before the
/// interpolation window. At the shortest accepted step this takes < 600 points.
#[derive(Default)]
pub(super) struct History {
    points: VecDeque<Sample>,
    slot: usize,
    stamp: f32,
}

impl History {
    pub(super) fn clear(&mut self) {
        self.points.clear();
    }

    /// The game's 36-entry ring advances backwards. Its timestamps are rounded
    /// floats, so check them for discontinuities but integrate the simulation
    /// step in double precision. Never write back to the ring.
    pub(super) fn update(&mut self, dt: f32, slot: usize, stamp: f32, xy: [f32; 2], native: [f32; 2]) -> Option<[f32; 2]> {
        if !(0.001..=0.05).contains(&dt) || slot >= SLOTS || !stamp.is_finite() || !(0.0..=3000.0_f32.powi(2)).contains(&(xy[0] * xy[0] + xy[1] * xy[1])) {
            self.clear();
            return None;
        }
        if (slot + 1) % SLOTS != self.slot || stamp < self.stamp || (stamp - self.stamp - dt).abs() > 0.005 {
            self.clear();
        }
        self.slot = slot;
        self.stamp = stamp;
        let now = self.points.back().map_or(0.0, |p| p.time + f64::from(dt));
        self.points.push_back(Sample { time: now, xy });
        while self.points.get(1).is_some_and(|p| p.time <= now - WINDOW) {
            self.points.pop_front();
        }

        let n = self.points.len();
        if n <= SLOTS || now - self.points[n - SLOTS].time >= WINDOW - 0.001 {
            return None;
        }
        // Only replace a complete, matching average. A reset or a different
        // query can make the engine return a partial/interpolated average.
        let mut mean = [0.0; 2];
        for p in self.points.iter().rev().take(SLOTS) {
            for (total, v) in mean.iter_mut().zip(p.xy) {
                *total += f64::from(v) / f64::from(COUNT);
            }
        }
        if !(0..2).all(|axis| (mean[axis] - f64::from(native[axis])).abs() < 0.02) {
            return None;
        }

        // Grow the window as samples arrive. Interpolate the vectors first,
        // since averaging speeds would lose direction changes during a turn.
        let start = self.points[0].time.max(now - WINDOW);
        let mut sum = [0.0; 2];
        let mut next = 1;
        for i in 0..COUNT {
            let t = start + (now - start) * (f64::from(i) / f64::from(COUNT - 1));
            while next + 1 < n && self.points[next].time < t {
                next += 1;
            }
            let (left, right) = (self.points[next - 1], self.points[next]);
            let fraction = (t - left.time) / (right.time - left.time);
            for (axis, total) in sum.iter_mut().enumerate() {
                let a = f64::from(left.xy[axis]);
                *total += a + (f64::from(right.xy[axis]) - a) * fraction;
            }
        }
        // Return to the game's single-precision vector after accumulating.
        #[allow(clippy::cast_possible_truncation)]
        Some(sum.map(|v| (v / f64::from(COUNT)) as f32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_low_fps_and_invalid_steps_pass_through() {
        for dt in [0.0, -1.0, f32::NAN, f32::INFINITY, 0.0001, STEP, 1.0 / 30.0, 0.1] {
            assert_eq!(spring_dt(dt).to_bits(), dt.to_bits());
        }
    }

    #[test]
    fn preserves_signed_and_partial_turn_rates() {
        for fps in [61, 90, 120, 150, 240, 500, 1000] {
            let dt = 1.0 / fps as f32;
            for error in [-1.0, -0.12, 0.0, 0.005, 0.75] {
                let rate = 300.0 * error * spring_dt(dt).powi(2) / dt;
                assert!((rate - 5.0 * error).abs() < 0.000002);
            }
        }
    }

    #[test]
    fn samples_at_sixty_hz_only_when_the_native_window_is_short() {
        for fps in [30, 60, 120, 150, 500, 1000] {
            let mut h = History::default();
            let dt = 1.0 / fps as f32;
            let mut result = None;
            for i in 0..=fps {
                let t = i as f32 * dt;
                let mean = t - 17.5 * dt;
                result = h.update(dt, SLOTS - 1 - i % SLOTS, t, [120.0 * t, -60.0 * t], [120.0 * mean, -60.0 * mean]);
            }
            if fps <= 60 {
                assert_eq!(result, None);
            } else {
                let [x, y] = result.unwrap();
                assert!((x - 85.0).abs() < 0.001 && (y + 42.5).abs() < 0.001);
            }
        }
    }

    #[test]
    fn rejects_a_mismatched_average_and_resets_after_skips() {
        let mut h = History::default();
        let xy = [230.0, 0.0];
        let mut feed = |i: usize, t, native| h.update(0.005, SLOTS - 1 - i % SLOTS, t, xy, native);
        for i in 0..SLOTS {
            assert_eq!(feed(i, i as f32 * 0.005, xy), None);
        }
        assert_eq!(feed(36, 0.180, [0.0; 2]), None);
        assert_eq!(feed(37, 0.185, xy), Some(xy));
        assert_eq!(feed(39, 0.19, xy), None);
        assert_eq!(feed(40, 0.9, xy), None);
        assert_eq!(h.points.len(), 1);
        assert_eq!(h.update(0.005, 2, 1.0, [f32::NAN, 0.0], xy), None);
        assert!(h.points.is_empty());
    }
}
