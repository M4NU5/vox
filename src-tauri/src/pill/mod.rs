//! The reading pill: a small black pill above the taskbar while Vox reads.
//! One row, left to right: level bars, the time read, then buttons to skip
//! back 5 s, pause, skip forward 5 s and, past a thin line, stop. Windows only.
//!
//! This file decides what the pill shows and where its buttons are, so it can
//! be tested anywhere. `window` draws it and takes the clicks.

#![cfg_attr(not(windows), allow(dead_code))]

use std::f32::consts::PI;
use std::time::Duration;

use crate::settings::Settings;
use crate::timeline::State;

#[cfg(windows)]
mod canvas;
#[cfg(windows)]
mod window;

#[cfg(windows)]
pub use window::{failed, refresh, start};

/// Show the pill if a reading has started. Elsewhere there is no pill.
#[cfg(not(windows))]
pub fn refresh() {}

/// Show that a reading failed. Elsewhere there is no pill.
#[cfg(not(windows))]
pub fn failed() {}

/// What the pill shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Hidden,
    /// Waiting for the first audio: a small orb with a breathing ring.
    Starting,
    Playing,
    Paused,
    /// Synthesis fell behind playback, so the reading waits for audio.
    CatchingUp,
    /// The reading failed: an orange mark on the orb for a few seconds.
    Failed,
}

impl Stage {
    /// The stage for a reading in `state` with `buffered` audio made so far.
    pub fn of(state: State, buffered: Duration) -> Stage {
        match state {
            State::Finished => Stage::Hidden,
            State::Loading if buffered.is_zero() => Stage::Starting,
            State::Loading => Stage::CatchingUp,
            State::Playing => Stage::Playing,
            State::Paused => Stage::Paused,
        }
    }

    /// The full pill with its controls, rather than the small orb.
    pub fn is_full(self) -> bool {
        matches!(self, Stage::Playing | Stage::Paused | Stage::CatchingUp)
    }
}

// Sizes are logical pixels at 96 DPI, measured from the pill's top left.
// The 1 px border is inside the pill.

/// The orb's width and height.
pub const ORB: f32 = 40.0;
pub const HEIGHT: f32 = 40.0;
/// The middle of the row, where everything is centred.
pub const MIDDLE: f32 = HEIGHT / 2.0;
pub const BARS: usize = 4;
pub const BAR_WIDTH: f32 = 3.0;
pub const BAR_PITCH: f32 = 5.0;
/// The tallest a bar grows.
pub const BAR_MAX: f32 = 22.0;
/// The border and 11 px of padding.
pub const BARS_LEFT: f32 = 12.0;
pub const TIME_LEFT: f32 = BARS_LEFT + BARS as f32 * BAR_PITCH - (BAR_PITCH - BAR_WIDTH) + 6.0;
/// Room for "00:00", so the pill keeps its width as the time grows.
pub const TIME_WIDTH: f32 = 38.0;
/// A button's width and height, and its hover circle's.
pub const BUTTON: f32 = 28.0;
const BUTTONS_LEFT: f32 = TIME_LEFT + TIME_WIDTH;
/// The 1 px line between forward and stop, with 1 px either side.
pub const SEPARATOR_X: f32 = BUTTONS_LEFT + 3.0 * BUTTON + 1.5;
const STOP_LEFT: f32 = SEPARATOR_X + 1.5;
/// Ends 5 px of padding and the border after stop.
pub const WIDTH: f32 = STOP_LEFT + BUTTON + 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Back,
    PlayPause,
    Forward,
    Stop,
}

impl Button {
    pub const ALL: [Button; 4] = [
        Button::Back,
        Button::PlayPause,
        Button::Forward,
        Button::Stop,
    ];

    /// The button's centre, from the pill's left edge.
    pub const fn x(self) -> f32 {
        let left = match self {
            Button::Back => BUTTONS_LEFT,
            Button::PlayPause => BUTTONS_LEFT + BUTTON,
            Button::Forward => BUTTONS_LEFT + 2.0 * BUTTON,
            Button::Stop => STOP_LEFT,
        };
        left + BUTTON / 2.0
    }
}

// The row's parts sit in order, inside the pill's padding, and centred.
const _: () = {
    assert!(BARS_LEFT + (BARS - 1) as f32 * BAR_PITCH + BAR_WIDTH < TIME_LEFT);
    assert!(Button::Back.x() - BUTTON / 2.0 == TIME_LEFT + TIME_WIDTH);
    assert!(Button::Forward.x() + BUTTON / 2.0 < SEPARATOR_X);
    assert!(SEPARATOR_X < Button::Stop.x() - BUTTON / 2.0);
    assert!(Button::Stop.x() + BUTTON / 2.0 <= WIDTH - 6.0);
    assert!(BAR_MAX <= HEIGHT - 2.0 * 6.0);
    assert!(BUTTON / 2.0 == MIDDLE - 6.0);
};

/// The button under `(x, y)` on the full pill, if any. Each takes a 28 px square.
pub fn button_at(x: f32, y: f32) -> Option<Button> {
    if (y - MIDDLE).abs() > BUTTON / 2.0 {
        return None;
    }
    Button::ALL
        .into_iter()
        .find(|b| (x - b.x()).abs() <= BUTTON / 2.0)
}

/// Bar `i`'s height at `now` seconds. `level` is the smoothed loudness.
/// With `motion` off, as when Windows' animation effects are off, bars hold still.
pub fn bar_height(stage: Stage, level: f32, now: f32, i: usize, motion: bool) -> f32 {
    let i = i as f32;
    match stage {
        // Inlay's meter: the loudness, with each bar wobbling on its own.
        // Silence between sentences keeps a low wobble, so it never looks
        // like the paused dots.
        Stage::Playing if motion => {
            let display = 0.14 + 0.86 * level;
            let wobble = 0.45 + 0.55 * (now * 7.0 + i * 1.7).sin().abs();
            (BAR_MAX * display * wobble).max(4.0 + 4.0 * wobble)
        }
        // Still, tall and short in turn.
        Stage::Playing => BAR_MAX * if i % 2.0 == 0.0 { 0.7 } else { 0.3 },
        // A low wave, a quarter turn apart, so it never flattens into the
        // paused dots. Still, it keeps that shape.
        Stage::CatchingUp => {
            let t = if motion { now * 5.0 } else { 0.0 };
            4.0 + 3.0 * (1.0 + (t - i * PI / 2.0).sin())
        }
        _ => 4.0,
    }
}

/// Moves the meter towards `target`: quick to rise, slow to fall, as Inlay's does.
pub fn smooth(previous: f32, target: f32) -> f32 {
    if target > previous {
        previous + (target - previous) * 0.6
    } else {
        previous * 0.86 + target * 0.14
    }
}

/// The time read so far, as m:ss.
pub fn clock(position: Duration) -> String {
    let seconds = position.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// What a button does, and the key that does the same, for its tooltip.
/// The key is empty when there isn't one.
pub fn tooltip(button: Button, paused: bool, settings: &Settings) -> (&'static str, String) {
    match button {
        Button::Back => ("Back 5 s", skip_label("CmdOrControl+Alt+Left", settings)),
        Button::Forward => (
            "Forward 5 s",
            skip_label("CmdOrControl+Alt+Right", settings),
        ),
        Button::PlayPause => {
            let key = if crate::tap_key::vk_for(&settings.read_tap_key) != 0 {
                tap_label(&settings.read_tap_key)
            } else {
                key_label(&settings.read_hotkey)
            };
            (if paused { "Resume" } else { "Pause" }, key)
        }
        Button::Stop => ("Stop", key_label(&settings.stop_hotkey)),
    }
}

/// A skip shortcut, or nothing if Read or Stop uses the same keys, since
/// then the skip key isn't registered. Compared as `apply_skip_hotkeys` does,
/// so modifier order doesn't matter.
fn skip_label(accelerator: &str, settings: &Settings) -> String {
    use tauri_plugin_global_shortcut::Shortcut;
    let id = |keys: &str| keys.trim().parse::<Shortcut>().ok().map(|s| s.id());
    let skip = id(accelerator);
    let taken = [&settings.read_hotkey, &settings.stop_hotkey]
        .iter()
        .any(|hotkey| skip.is_some() && id(hotkey) == skip);
    if taken {
        String::new()
    } else {
        key_label(accelerator)
    }
}

/// A shortcut the way Windows writes it: `CmdOrControl+Alt+Left` is `Ctrl+Alt+←`.
fn key_label(accelerator: &str) -> String {
    let accelerator = accelerator.trim();
    if accelerator.is_empty() {
        return String::new();
    }
    accelerator
        .split('+')
        .map(|part| match part {
            "CmdOrControl" | "CommandOrControl" | "CmdOrCtrl" | "CommandOrCtrl" | "Control" => {
                "Ctrl"
            }
            "Left" => "←",
            "Right" => "→",
            "Up" => "↑",
            "Down" => "↓",
            other => other,
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// A tap key's name as Settings shows it: `rightCtrl` is `Right Ctrl`.
fn tap_label(id: &str) -> String {
    let mut label = String::new();
    for (i, c) in id.chars().enumerate() {
        if i == 0 {
            label.extend(c.to_uppercase());
        } else if c.is_uppercase() {
            label.push(' ');
            label.push(c);
        } else {
            label.push(c);
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_follow_the_reading() {
        let none = Duration::ZERO;
        let some = Duration::from_secs(2);
        assert_eq!(Stage::of(State::Loading, none), Stage::Starting);
        assert_eq!(Stage::of(State::Loading, some), Stage::CatchingUp);
        assert_eq!(Stage::of(State::Playing, some), Stage::Playing);
        assert_eq!(Stage::of(State::Paused, some), Stage::Paused);
        assert_eq!(Stage::of(State::Finished, some), Stage::Hidden);
        assert!(!Stage::Starting.is_full());
        assert!(!Stage::Failed.is_full());
        assert!(Stage::CatchingUp.is_full());
    }

    #[test]
    fn the_row_matches_the_design() {
        // Level bars, a 38 px time slot, three 28 px buttons, a line, stop.
        assert_eq!(TIME_LEFT, 36.0);
        assert_eq!(Button::ALL.map(Button::x), [88.0, 116.0, 144.0, 175.0]);
        assert_eq!(SEPARATOR_X, 159.5);
        assert_eq!((WIDTH, HEIGHT), (195.0, 40.0));
        // The orb is as tall as the pill, so opening only widens it.
        assert_eq!(ORB, HEIGHT);
    }

    #[test]
    fn each_button_is_found_at_its_centre_and_nowhere_else() {
        for b in Button::ALL {
            assert_eq!(button_at(b.x(), MIDDLE), Some(b));
            // Its 28 px square, corner to corner.
            assert_eq!(button_at(b.x() - 13.5, MIDDLE - 13.5), Some(b));
            assert_eq!(button_at(b.x() + 13.5, MIDDLE + 13.5), Some(b));
        }
        // Not the bars, the time, the line or the padding above and below.
        assert_eq!(button_at(BARS_LEFT + 4.0, MIDDLE), None);
        assert_eq!(button_at(TIME_LEFT + TIME_WIDTH / 2.0, MIDDLE), None);
        assert_eq!(button_at(SEPARATOR_X, MIDDLE), None);
        assert_eq!(button_at(Button::Stop.x(), 2.0), None);
        assert_eq!(button_at(Button::Stop.x(), HEIGHT - 2.0), None);
        assert_eq!(button_at(WIDTH - 2.0, MIDDLE), None);
    }

    #[test]
    fn bars_are_dots_unless_playing_or_waiting() {
        for motion in [true, false] {
            for i in 0..BARS {
                assert_eq!(bar_height(Stage::Paused, 1.0, 3.3, i, motion), 4.0);
                let playing = bar_height(Stage::Playing, 1.0, 3.3, i, motion);
                assert!((4.0..=BAR_MAX).contains(&playing), "{playing}");
                let waiting = bar_height(Stage::CatchingUp, 0.0, 3.3, i, motion);
                assert!((4.0..=10.0).contains(&waiting), "{waiting}");
            }
        }
        // Silence between sentences keeps the moving meter above the dots.
        for step in 0..200 {
            let now = step as f32 * 0.013;
            for i in 0..BARS {
                let silent = bar_height(Stage::Playing, 0.0, now, i, true);
                assert!((5.5..=8.0).contains(&silent), "{now}: {silent}");
            }
        }
    }

    #[test]
    fn catching_up_never_looks_paused() {
        // Paused is four dots. Waiting always has a bar near full height,
        // moving or still, so the two never match.
        for motion in [true, false] {
            for step in 0..200 {
                let now = step as f32 * 0.013;
                let tallest = (0..BARS)
                    .map(|i| bar_height(Stage::CatchingUp, 0.0, now, i, motion))
                    .fold(0.0, f32::max);
                assert!(tallest > 9.0, "{now}: {tallest}");
            }
        }
    }

    #[test]
    fn still_bars_hold_their_shape() {
        for stage in [Stage::Playing, Stage::CatchingUp] {
            for i in 0..BARS {
                assert_eq!(
                    bar_height(stage, 0.2, 1.0, i, false),
                    bar_height(stage, 0.9, 7.5, i, false)
                );
            }
        }
    }

    #[test]
    fn the_meter_rises_fast_and_falls_slowly() {
        assert!(smooth(0.0, 1.0) >= 0.6);
        assert!(smooth(1.0, 0.0) >= 0.8);
    }

    #[test]
    fn the_clock_reads_minutes_and_seconds() {
        assert_eq!(clock(Duration::from_millis(12_900)), "0:12");
        assert_eq!(clock(Duration::from_secs(605)), "10:05");
    }

    #[test]
    fn tooltips_name_the_keys_in_settings() {
        let mut s = Settings::default();
        assert_eq!(
            tooltip(Button::Back, false, &s),
            ("Back 5 s", "Ctrl+Alt+←".to_string())
        );
        assert_eq!(
            tooltip(Button::Forward, false, &s),
            ("Forward 5 s", "Ctrl+Alt+→".to_string())
        );
        assert_eq!(
            tooltip(Button::PlayPause, false, &s),
            ("Pause", "Ctrl+Alt+R".to_string())
        );
        assert_eq!(
            tooltip(Button::Stop, false, &s),
            ("Stop", "Ctrl+Alt+S".to_string())
        );
        s.read_tap_key = "rightCtrl".into();
        assert_eq!(
            tooltip(Button::PlayPause, true, &s),
            ("Resume", "Right Ctrl".to_string())
        );
        s.read_tap_key = "f13".into();
        assert_eq!(tooltip(Button::PlayPause, false, &s).1, "F13");
        s.stop_hotkey = String::new();
        assert_eq!(tooltip(Button::Stop, false, &s).1, "");
        // Stop on Ctrl+Alt+Left means that key no longer skips back.
        s.stop_hotkey = "CmdOrControl+Alt+Left".into();
        assert_eq!(tooltip(Button::Back, false, &s).1, "");
        s.stop_hotkey = "Alt+Control+Left".into();
        assert_eq!(tooltip(Button::Back, false, &s).1, "");
        assert_eq!(tooltip(Button::Forward, false, &s).1, "Ctrl+Alt+→");
    }
}
