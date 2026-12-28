//! Mouse keys sample the current speed at input events and repeat deadlines.

use embassy_time::{Duration, Instant};
use heapless::Vec;
use rmk_types::keycode::HidKeyCode;

use crate::config::MouseKeyConfig;
use crate::event::{KeyboardEvent, KeyboardEventSource};
use crate::hid::MouseReport;

const INTERVAL: Duration = Duration::from_millis(20);
// A stalled HID writer must not replay the entire pause as one large motion.
const MAX_ELAPSED_MS: u64 = 4 * INTERVAL.as_millis();
// Keep 1/64000-count fractions so each axis's remainder fits in u16.
const UNITS_PER_COUNT: u32 = 1000 * 4 * 16;

#[derive(Clone, Copy)]
enum Rate {
    Ramp(MouseKeyConfig),
    /// Quarter-counts per second, also representing wheel rates below one unit per second.
    Fixed(u32),
}

/// A negative/positive net holder count selects the negative/positive direction of each axis.
struct Motion {
    held: [i8; 2],
    /// Fractional distance along each axis, cleared when its direction changes.
    remainder: [u16; 2],
    /// Saturates at the longest configurable acceleration time.
    age_ms: u16,
    last_update: Instant,
}

impl Motion {
    const IDLE: Self = Self {
        held: [0; 2],
        remainder: [0; 2],
        age_ms: 0,
        last_update: Instant::MIN,
    };

    fn deadline(&self) -> Option<Instant> {
        (self.held != [0, 0]).then(|| self.last_update + INTERVAL)
    }

    /// Settle motion under the old direction and rate up to this event.
    fn advance(&mut self, now: Instant, rate: Rate) -> [i16; 2] {
        if self.held == [0, 0] {
            return [0, 0];
        }
        let end = now.as_millis();
        let delta = end - self.last_update.as_millis();
        self.age_ms = (u64::from(self.age_ms) + delta).min(u64::from(u16::MAX)) as u16;
        let elapsed = delta.min(MAX_ELAPSED_MS) as u32;
        self.last_update = now;
        let quarters_per_second = match rate {
            Rate::Fixed(rate) => rate,
            Rate::Ramp(config) => {
                let initial = u32::from(config.initial_speed());
                let max = u32::from(config.max_speed());
                let duration = u32::from(config.acceleration_time_ms());
                let age = u32::from(self.age_ms);
                let speed = if age < duration {
                    initial + (max - initial) * age / duration
                } else {
                    max
                };
                4 * speed
            }
        };

        // Rate × milliseconds gives 1/4000-count units. The interval cap keeps the product in u32.
        let distance = u64::from(quarters_per_second * elapsed);
        let projection = if self.held[0] != 0 && self.held[1] != 0 {
            181 // 256 / sqrt(2), rounded
        } else {
            256
        };
        // Combine the projection's /256 with ×16 to get 1/64000-count units.
        let projected = (distance * projection / 16) as u32;
        core::array::from_fn(|axis| {
            let direction = i16::from(self.held[axis].signum());
            if direction == 0 {
                return 0;
            }
            let total = u32::from(self.remainder[axis]) + projected;
            self.remainder[axis] = (total % UNITS_PER_COUNT) as u16;
            // Even at 2 × u16::MAX counts/s an 80 ms interval fits in a signed 16-bit HID axis.
            direction * (total / UNITS_PER_COUNT) as i16
        })
    }

    fn direction(&mut self, axis: usize, sign: i8, pressed: bool, now: Instant, rate: Rate) -> [i16; 2] {
        let current = self.held[axis];
        let next = current.saturating_add(if pressed { sign } else { -sign });
        if current.signum() == next.signum() {
            self.held[axis] = next;
            return [0, 0];
        }

        let was_idle = self.held == [0, 0];
        let mut delta = self.advance(now, rate);
        self.held[axis] = next;
        self.remainder[axis] = 0;
        if was_idle {
            self.age_ms = 0;
            self.last_update = now;
        }
        if pressed && current == 0 {
            delta[axis] = i16::from(sign);
        }
        delta
    }
}

pub(crate) struct MouseState {
    pub buttons: u8,
    /// Sources holding each MouseAccel key, paired with that key's bit.
    speed_sources: Vec<(KeyboardEventSource, u8), 8>,
    cursor: Motion,
    wheel: Motion,
}

impl MouseState {
    pub fn new() -> Self {
        Self {
            buttons: 0,
            speed_sources: Vec::new(),
            cursor: Motion::IDLE,
            wheel: Motion::IDLE,
        }
    }

    /// One bit per held MouseAccel key. Mouse keys give priority to the lowest key number.
    fn speed_keys(&self) -> u8 {
        self.speed_sources.iter().fold(0, |keys, (_, bit)| keys | bit)
    }

    /// Pointing devices use the fastest held key, independently of the mouse-key ramp.
    pub(super) fn pointing_speed_quarters(&self) -> u8 {
        match self.speed_keys() {
            0b000 => 4,
            0b001 => 1,
            0b010 | 0b011 => 2,
            _ => 8,
        }
    }

    pub fn update(
        &mut self,
        input: Option<(HidKeyCode, KeyboardEvent)>,
        now: Instant,
        config: MouseKeyConfig,
    ) -> Option<MouseReport> {
        use HidKeyCode::*;
        let old_speed_keys = self.speed_keys();
        let max_speed = u32::from(config.max_speed());
        let (cursor_rate, wheel_scale) = match old_speed_keys {
            0 => (Rate::Ramp(config), 4),
            bits if bits & 0b001 != 0 => (Rate::Fixed(max_speed), 1),
            bits if bits & 0b010 != 0 => (Rate::Fixed(2 * max_speed), 4),
            _ => (Rate::Fixed(8 * max_speed), 8),
        };
        let wheel_rate = Rate::Fixed(wheel_scale * u32::from(config.scroll_speed()));
        let mut report = MouseReport {
            buttons: self.buttons,
            ..Default::default()
        };
        let Some((key, event)) = input else {
            if self.cursor.deadline().is_some_and(|deadline| deadline <= now) {
                [report.x, report.y] = self.cursor.advance(now, cursor_rate);
            }
            if self.wheel.deadline().is_some_and(|deadline| deadline <= now) {
                [report.pan, report.wheel] = self.wheel.advance(now, wheel_rate);
            }
            return motion_report(report);
        };
        let pressed = event.pressed;
        let (wheel, axis, sign) = match key {
            MouseLeft => (false, 0, -1),
            MouseRight => (false, 0, 1),
            MouseUp => (false, 1, -1),
            MouseDown => (false, 1, 1),
            MouseWheelLeft => (true, 0, -1),
            MouseWheelRight => (true, 0, 1),
            MouseWheelUp => (true, 1, 1),
            MouseWheelDown => (true, 1, -1),
            MouseAccel0 | MouseAccel1 | MouseAccel2 => {
                let bit = 1 << (key as u8 - MouseAccel0 as u8);
                // A macro's keys have no physical owner. Any event on the same key can release them.
                self.speed_sources.retain(|&(source, held)| match source {
                    KeyboardEventSource::Macro => held != bit,
                    _ => source != event.source,
                });
                if pressed && self.speed_sources.push((event.source, bit)).is_err() {
                    warn!("Too many MouseAccel keys held, dropped {:?}", key);
                }
                let speed_keys = self.speed_keys();
                let higher_priority_mask = bit - 1;
                if speed_keys == old_speed_keys || speed_keys & higher_priority_mask != 0 {
                    return None;
                }
                [report.x, report.y] = self.cursor.advance(now, cursor_rate);
                [report.pan, report.wheel] = self.wheel.advance(now, wheel_rate);
                // Leaving slow or medium restarts the ramp.
                if old_speed_keys & 0b011 != 0 {
                    self.cursor.age_ms = 0;
                }
                return motion_report(report);
            }
            key if (MouseBtn1..=MouseBtn8).contains(&key) => {
                let mask = 1 << (key as u8 - MouseBtn1 as u8);
                self.buttons = if pressed {
                    self.buttons | mask
                } else {
                    self.buttons & !mask
                };
                if report.buttons == self.buttons {
                    return None;
                }
                report.buttons = self.buttons;
                return Some(report);
            }
            _ => return None,
        };

        if wheel && matches!(event.source, KeyboardEventSource::RotaryEncoder(_)) {
            if !pressed {
                return None;
            }
            let mut step = [0; 2];
            step[axis] = i16::from(sign);
            [report.pan, report.wheel] = step;
        } else if wheel {
            [report.pan, report.wheel] = self.wheel.direction(axis, sign, pressed, now, wheel_rate);
        } else {
            [report.x, report.y] = self.cursor.direction(axis, sign, pressed, now, cursor_rate);
        }
        motion_report(report)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.cursor.deadline(), self.wheel.deadline()) {
            (Some(cursor), Some(wheel)) => Some(cursor.min(wheel)),
            (cursor, wheel) => cursor.or(wheel),
        }
    }
}

fn motion_report(report: MouseReport) -> Option<MouseReport> {
    ((report.x | report.y | report.pan | report.wheel) != 0).then_some(report)
}

#[cfg(test)]
mod tests {
    use HidKeyCode::{MouseAccel0, MouseAccel1, MouseAccel2, MouseDown, MouseLeft, MouseRight, MouseWheelDown};

    use super::*;

    impl MouseState {
        fn key(&mut self, key: HidKeyCode, pressed: bool, ms: u64, config: MouseKeyConfig) -> Option<MouseReport> {
            self.update(
                Some((key, KeyboardEvent::keycode(key, pressed))),
                Instant::from_millis(ms),
                config,
            )
        }

        fn tick(&mut self, ms: u64, config: MouseKeyConfig) -> Option<MouseReport> {
            self.update(None, Instant::from_millis(ms), config)
        }
    }

    #[test]
    fn ramp_samples_speed_at_each_update_including_release() {
        // A 50 ms press sampled at 20, 40 and 50 ms starts with one count, then
        // adds 120 × .020 + 240 × .020 + 300 × .010 = 10.2 counts from a zero start.
        for (initial, hold, interval, expected) in [
            (0, 1, 20, 1),
            (150, 1, 20, 1),
            (0, 50, 20, 11),
            (150, 50, 20, 17),
            (0, 50, 37, 13), // a late tick, then 13 ms of motion on release
            (0, 200, 20, 133),
            (0, 207, 37, 150), // the final interval crosses the end of the ramp
            (0, 1000, 20, 1093),
        ] {
            let cfg = MouseKeyConfig::new(initial, 1200, 200, 10);
            let mut mouse = MouseState::new();
            let mut x = mouse.key(MouseRight, true, 0, cfg).unwrap().x;
            for t in (interval as u64..hold).step_by(interval) {
                x += mouse.tick(t, cfg).map_or(0, |r| r.x);
            }
            x += mouse.key(MouseRight, false, hold, cfg).map_or(0, |r| r.x);
            assert_eq!(x, expected, "initial={initial}, hold={hold}, interval={interval}");
            assert_eq!(mouse.next_deadline(), None);
        }
    }

    #[test]
    fn sprint_doubles_cruising_speed_and_releases_to_the_normal_curve() {
        let cfg = MouseKeyConfig::new(0, 1200, 200, 10);
        let mut mouse = MouseState::new();
        mouse.key(MouseAccel2, true, 0, cfg);
        mouse.key(MouseRight, true, 0, cfg);
        for t in (20..=100).step_by(20) {
            assert_eq!(mouse.tick(t, cfg).unwrap().x, 48);
        }
        assert!(mouse.key(MouseAccel2, false, 100, cfg).is_none());
        assert_eq!(mouse.tick(120, cfg).unwrap().x, 14); // 720 counts/s for the last 20 ms
        for t in (140..=200).step_by(20) {
            mouse.tick(t, cfg);
        }
        assert_eq!(mouse.tick(220, cfg).unwrap().x, 24);
        mouse.key(MouseAccel2, true, 220, cfg);
        assert_eq!(mouse.tick(240, cfg).unwrap().x, 48);
        mouse.key(MouseAccel2, false, 240, cfg);
        assert_eq!(mouse.tick(260, cfg).unwrap().x, 24);
    }

    #[test]
    fn one_release_clears_a_repeated_speed_key() {
        let cfg = MouseKeyConfig::new(0, 1200, 200, 10);
        let mut mouse = MouseState::new();
        mouse.key(MouseRight, true, 0, cfg);
        for key in [MouseAccel2, MouseAccel1, MouseAccel0, MouseAccel0] {
            mouse.key(key, true, 0, cfg);
        }
        assert_eq!(mouse.tick(20, cfg).unwrap().x, 6);
        mouse.key(MouseAccel0, false, 20, cfg);
        assert_eq!(mouse.tick(40, cfg).unwrap().x, 12);
        mouse.key(MouseAccel2, false, 40, cfg);
        mouse.key(MouseAccel1, false, 40, cfg);
        assert_eq!(mouse.tick(60, cfg).unwrap().x, 2); // 20 ms after restarting the ramp
    }

    #[test]
    fn a_speed_lasts_until_its_last_source_releases() {
        let cfg = MouseKeyConfig::new(0, 1200, 200, 10);
        let mut mouse = MouseState::new();
        for (col, pressed, quarters) in [(0, true, 1), (1, true, 1), (1, true, 1), (0, false, 1), (1, false, 4)] {
            let event = KeyboardEvent::key(0, col, pressed);
            mouse.update(Some((MouseAccel0, event)), Instant::from_millis(0), cfg);
            assert_eq!(
                mouse.pointing_speed_quarters(),
                quarters,
                "col={col}, pressed={pressed}"
            );
        }
    }

    #[test]
    fn leaving_slow_through_sprint_restarts_the_ramp() {
        let cfg = MouseKeyConfig::new(0, 1200, 200, 10);
        let mut mouse = MouseState::new();
        mouse.key(MouseRight, true, 0, cfg);
        for t in (20..=400).step_by(20) {
            mouse.tick(t, cfg);
        }
        mouse.key(MouseAccel0, true, 400, cfg);
        mouse.key(MouseAccel2, true, 400, cfg);
        mouse.key(MouseAccel0, false, 420, cfg);
        mouse.key(MouseAccel2, false, 440, cfg);
        // Ramp restarted at 420 ms: 240 counts/s, not 1200.
        assert_eq!(mouse.tick(460, cfg).unwrap().x, 4);
    }

    #[test]
    fn slow_scrolling_accumulates_subunits_and_stops_on_release() {
        let cfg = MouseKeyConfig::new(0, 600, 200, 1);
        let mut mouse = MouseState::new();
        mouse.key(MouseAccel0, true, 0, cfg);
        assert_eq!(mouse.key(MouseWheelDown, true, 0, cfg).unwrap().wheel, -1);
        for t in (20..4000).step_by(20) {
            assert!(mouse.tick(t, cfg).is_none());
        }
        assert_eq!(mouse.tick(4000, cfg).unwrap().wheel, -1);
        assert!(mouse.key(MouseWheelDown, false, 4000, cfg).is_none());
        assert!(mouse.tick(8000, cfg).is_none());
    }

    #[test]
    fn slow_diagonal_scrolling_accumulates_fractional_distance() {
        let cfg = MouseKeyConfig::new(0, 600, 200, 1);
        let mut mouse = MouseState::new();
        mouse.key(MouseAccel0, true, 0, cfg);
        mouse.key(MouseWheelDown, true, 0, cfg);
        mouse.key(HidKeyCode::MouseWheelLeft, true, 0, cfg);
        let (mut pan, mut wheel) = (0, 0);
        for t in (20..=60_000).step_by(20) {
            if let Some(r) = mouse.tick(t, cfg) {
                pan += r.pan;
                wheel += r.wheel;
            }
        }
        // 0.25 units/s × 60 s × 181/256 gives 10 whole units along each axis.
        assert_eq!((pan, wheel), (-10, -10));
        mouse.key(MouseWheelDown, false, 60_000, cfg);
        mouse.key(HidKeyCode::MouseWheelLeft, false, 60_000, cfg);
        assert!(mouse.tick(60_020, cfg).is_none());
        assert_eq!(mouse.next_deadline(), None);
    }

    #[test]
    fn long_holds_stay_at_top_speed_after_the_maximum_ramp_time() {
        let cfg = MouseKeyConfig::new(0, 1000, u16::MAX, 10);
        let mut mouse = MouseState::new();
        mouse.key(MouseRight, true, 0, cfg);
        for (ms, expected) in [(65_535, 80), (65_555, 20), (131_071, 80), (131_091, 20)] {
            assert_eq!(mouse.tick(ms, cfg).unwrap().x, expected, "held for {ms} ms");
        }
    }

    #[test]
    fn cursor_and_pan_report_only_the_axes_due_at_each_deadline() {
        let cfg = MouseKeyConfig::new(0, 1000, 0, 100);
        let mut mouse = MouseState::new();
        mouse.key(MouseRight, true, 0, cfg);
        let first_pan = mouse.key(HidKeyCode::MouseWheelLeft, true, 10, cfg).unwrap();
        assert_eq!((first_pan.x, first_pan.pan), (0, -1));
        for (ms, expected) in [(20, (20, 0)), (30, (0, -2)), (55, (35, -2))] {
            let r = mouse.tick(ms, cfg).unwrap();
            assert_eq!((r.x, r.pan), expected);
        }
    }

    #[test]
    fn diagonal_travel_keeps_its_speed_and_opposite_keys_cancel() {
        let cfg = MouseKeyConfig::new(1000, 1000, 0, 10);
        let mut mouse = MouseState::new();
        mouse.key(MouseLeft, true, 0, cfg);
        mouse.key(MouseLeft, true, 0, cfg);
        mouse.key(MouseLeft, false, 0, cfg);
        let first_down = mouse.key(MouseDown, true, 0, cfg).unwrap();
        assert_eq!((first_down.x, first_down.y), (0, 1));
        let (mut x, mut y) = (0, 0);
        for t in (20..=1000).step_by(20) {
            let r = mouse.tick(t, cfg).unwrap();
            x += r.x;
            y += r.y;
        }
        assert_eq!((x, y), (-707, 707));
        mouse.key(MouseDown, false, 1000, cfg);
        mouse.key(MouseRight, true, 1000, cfg);
        assert_eq!(mouse.next_deadline(), None);
        assert!(mouse.key(MouseLeft, false, 1020, cfg).is_none());
        assert_eq!(mouse.tick(1040, cfg).unwrap().x, 20);
    }

    #[test]
    fn late_wakeup_limits_catch_up_at_full_range_cursor_and_scroll_speeds() {
        let cfg = MouseKeyConfig::new(0, u16::MAX, u16::MAX, u16::MAX);
        // One millisecond before the ramp ends, the cursor does 65_534 counts/s,
        // or 131_070 in sprint. Only the last 80 ms belong in this report.
        for (sprint, expected) in [(false, 5242), (true, 10485)] {
            let mut mouse = MouseState::new();
            if sprint {
                mouse.key(MouseAccel2, true, 0, cfg);
            }
            mouse.key(MouseRight, true, 0, cfg);
            mouse.key(MouseWheelDown, true, 0, cfg);
            let r = mouse.tick(65_534, cfg).unwrap();
            assert_eq!((r.x, r.wheel), (expected, -expected));
            assert!(mouse.tick(65_534, cfg).is_none());
            assert_eq!(mouse.next_deadline(), Some(Instant::from_millis(65_554)));
        }
    }
}
