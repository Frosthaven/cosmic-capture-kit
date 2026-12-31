//! Key repeat for the picker's keys when no key event of ours reports a hold.
//!
//! While a fullscreen application is in front, the capture picker has no keyboard focus. Its
//! keys arrive as system-wide hotkeys instead (`platform::mac::picker_keys`,
//! `platform::windows::picker_keys`). A hotkey reports a press and nothing while the key
//! stays down, so a held arrow would move one pixel. [`Repeater`] makes the repeats.
//!
//! It is shared because the rule is the same on both platforms. What differs stays in each
//! plugin: how a press arrives, how a release is noticed, and where the user's own repeat
//! speed is read from.
//!
//! Dead on Linux outside the tests: nothing registers a picker hotkey there.

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use crate::shortcuts::PickerHotkey;
use std::time::{Duration, Instant};

/// The longest one hold may keep repeating. A release the window server never delivered
/// would otherwise repeat until the set is released; no real nudge or zoom lasts this long.
const MAX_HOLD: Duration = Duration::from_secs(20);

/// One key being held, for [`Repeater`].
struct Held {
    id: u32,
    pressed_at: Instant,
    last_fire: Instant,
}

/// The synthesized key repeat: which hotkeys are held, and which of them fire again now.
///
/// Time is always passed in, so the whole machine is a function of its inputs.
///
/// Pure, and unit-tested.
pub(crate) struct Repeater {
    delay: Duration,
    interval: Duration,
    held: Vec<Held>,
}

impl Repeater {
    pub(crate) fn new(delay: Duration, interval: Duration) -> Self {
        Repeater { delay, interval, held: Vec::new() }
    }

    /// A repeating key went down. A second press of a key already held restarts its hold.
    pub(crate) fn press(&mut self, id: u32, now: Instant) {
        self.held.retain(|h| h.id != id);
        self.held.push(Held { id, pressed_at: now, last_fire: now });
    }

    /// The key came up: its repeats stop.
    pub(crate) fn release(&mut self, id: u32) {
        self.held.retain(|h| h.id != id);
    }

    /// The ids that repeat at `now`, in press order. A key fires at most once per call, first
    /// after the delay and then once per interval. A hold older than [`MAX_HOLD`] is dropped.
    pub(crate) fn due(&mut self, now: Instant) -> Vec<u32> {
        self.held.retain(|h| now.saturating_duration_since(h.pressed_at) <= MAX_HOLD);
        let mut out = Vec::new();
        for h in &mut self.held {
            if now.saturating_duration_since(h.pressed_at) >= self.delay
                && now.saturating_duration_since(h.last_fire) >= self.interval
            {
                h.last_fire = now;
                out.push(h.id);
            }
        }
        out
    }

    #[cfg(test)]
    fn holding(&self) -> usize {
        self.held.len()
    }
}

/// What a registered key did, as the app must replay it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    /// The key went down.
    Press(PickerHotkey),
    /// The key is still down and repeats.
    Repeat(PickerHotkey),
    /// The key came up.
    Release(PickerHotkey),
}

/// The user's key-repeat timing on Windows, as `(delay, interval)`, from the two raw system
/// settings.
///
/// `delay` is `SPI_GETKEYBOARDDELAY`: 0 to 3, about 250ms to 1 second in equal steps.
/// `speed` is `SPI_GETKEYBOARDSPEED`: 0 to 31, about 2.5 to 30 repeats a second. Values out
/// of range are clamped, so a bad read cannot make a key fire without pause.
///
/// Pure, and unit-tested.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_repeat_timing(delay: i32, speed: u32) -> (Duration, Duration) {
    let delay = Duration::from_millis(250 * (delay.clamp(0, 3) as u64 + 1));
    let per_second = 2.5 + 27.5 * f64::from(speed.min(31)) / 31.0;
    (delay, Duration::from_secs_f64(1.0 / per_second))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: Duration = Duration::from_millis(500);
    const INTERVAL: Duration = Duration::from_millis(80);

    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    #[test]
    fn a_tap_never_repeats() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        assert!(r.due(ms(t0, 16)).is_empty());
        r.release(1);
        assert!(r.due(ms(t0, 900)).is_empty());
    }

    #[test]
    fn a_hold_repeats_after_the_delay_and_then_once_per_interval() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        assert!(r.due(ms(t0, 499)).is_empty());
        assert_eq!(r.due(ms(t0, 500)), [1]);
        // The poll ticks faster than the interval: no second fire until it has passed.
        assert!(r.due(ms(t0, 516)).is_empty());
        assert!(r.due(ms(t0, 579)).is_empty());
        assert_eq!(r.due(ms(t0, 580)), [1]);
    }

    #[test]
    fn a_release_stops_the_repeat() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        assert_eq!(r.due(ms(t0, 600)), [1]);
        r.release(1);
        assert!(r.due(ms(t0, 2000)).is_empty());
        assert_eq!(r.holding(), 0);
    }

    #[test]
    fn two_held_keys_repeat_on_their_own_clocks() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        r.press(2, ms(t0, 300));
        assert_eq!(r.due(ms(t0, 500)), [1]);
        assert_eq!(r.due(ms(t0, 800)), [1, 2]);
        r.release(1);
        assert_eq!(r.due(ms(t0, 900)), [2]);
    }

    #[test]
    fn a_second_press_of_a_held_key_restarts_its_hold() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        r.press(1, ms(t0, 400));
        assert_eq!(r.holding(), 1);
        assert!(r.due(ms(t0, 600)).is_empty());
        assert_eq!(r.due(ms(t0, 900)), [1]);
    }

    #[test]
    fn a_hold_whose_release_never_arrived_is_dropped() {
        let t0 = Instant::now();
        let mut r = Repeater::new(DELAY, INTERVAL);
        r.press(1, t0);
        assert_eq!(r.due(t0 + MAX_HOLD), [1]);
        assert!(r.due(t0 + MAX_HOLD + Duration::from_millis(100)).is_empty());
        assert_eq!(r.holding(), 0);
    }

    #[test]
    fn windows_settings_map_onto_their_documented_range() {
        let (slow_delay, slow) = windows_repeat_timing(3, 0);
        assert_eq!((slow_delay, slow), (Duration::from_secs(1), Duration::from_millis(400)));
        let (fast_delay, fast) = windows_repeat_timing(0, 31);
        assert_eq!(fast_delay, Duration::from_millis(250));
        assert!(fast >= Duration::from_millis(33) && fast < Duration::from_millis(34));
        // Out of range clamps to the nearest end.
        assert_eq!(windows_repeat_timing(-5, 900), windows_repeat_timing(0, 31));
        assert_eq!(windows_repeat_timing(9, 0), windows_repeat_timing(3, 0));
    }
}
