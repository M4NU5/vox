//! The reading pill's window: a layered, topmost popup above the taskbar. It
//! takes clicks but never focus, so the app being read keeps the keyboard.
//! It runs on its own thread. While it shows, a 16 ms timer reads the
//! reading's state and redraws. The morphing follows Inlay's recording pill
//! (`Windows/src/overlay.rs` on Inlay's `windows-glacier-ui` branch).

use std::f32::consts::{PI, TAU};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::canvas::{alpha, mix, Canvas, Rect};
use super::{
    bar_height, button_at, smooth, Button, Stage, BARS, BARS_LEFT, BAR_PITCH, BAR_WIDTH, BUTTON,
    HEIGHT, MIDDLE, ORB, SEPARATOR_X, TIME_LEFT, TIME_WIDTH, WIDTH,
};
use crate::reader::AppState;

const PILL: u32 = 0x05080B;
const ORB_FILL: u32 = 0x0E161D;
const BORDER: u32 = 0x2E4556;
const ACCENT: u32 = 0xA7D6F5;
const INK: u32 = 0xEDF5FA;
const MUTED: u32 = 0xA4B8C7;
const FAINT: u32 = 0x6F8798;
const HOVER: u32 = 0x1B2833;
const TIP: u32 = 0x222C35;
const ORANGE: u32 = 0xFF9F0A;

const FRAME_TIMER: usize = 1;
const WM_REFRESH: u32 = WM_APP + 1;
/// Not in the windows-sys features this crate uses.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Seconds for one shape to morph into another.
const MORPH: f32 = 0.35;
/// The orb opening into the pill takes longer, so it visibly opens.
const MORPH_OPEN: f32 = 0.5;
/// How far the starting orb's ring reaches past the orb: a 2 px line whose
/// middle sits 4 px out.
const RING: f32 = 5.0;
/// Seconds to grow in on appearing and shrink out on leaving.
const FADE: f32 = 0.2;
/// Hover this long before a tooltip shows.
const TIP_DELAY: f32 = 0.4;
/// How long a failure stays up.
const FAILED_FOR: Duration = Duration::from_secs(4);

// The window is a fixed canvas, in logical pixels. The pill sits at its
// bottom centre with room around it for the shadow and above it for a
// tooltip. Fully transparent pixels let clicks through.
const MARGIN: f32 = 16.0;
const TIP_SPACE: f32 = 34.0;
const CANVAS_WIDTH: f32 = 300.0;
const CANVAS_HEIGHT: f32 = MARGIN + TIP_SPACE + HEIGHT + MARGIN;
/// Inlay's pill sits this far above the work area's bottom edge. So does this one.
const ABOVE_TASKBAR: f32 = 24.0;

/// What the pill needs to know each frame.
pub struct Snapshot {
    pub stage: Stage,
    /// Loudness of the audio playing, 0 to 1.
    pub level: f32,
    pub position: Duration,
}

/// What a click asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press(Button),
    /// The orb was clicked while waiting for the first audio.
    Cancel,
    /// The failed orb was clicked.
    OpenVox,
}

/// How the pill reads the app and acts on it. Tests pass fakes.
pub struct Hooks {
    pub snapshot: Box<dyn Fn() -> Snapshot + Send + Sync>,
    pub act: Box<dyn Fn(Action) + Send + Sync>,
    pub tooltip: Box<dyn Fn(Button, bool) -> (String, String) + Send + Sync>,
    /// A system setting changed, such as light or dark mode.
    pub settings_changed: Box<dyn Fn() + Send + Sync>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
static WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static FAILED_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// The pill while it shows. Only the pill's thread touches it.
static PILL_STATE: Mutex<Option<Pill>> = Mutex::new(None);
/// A system setting changed, so animation effects may have been turned on or off.
static MOTION_CHANGED: AtomicBool = AtomicBool::new(false);

/// Starts the pill for the app.
pub fn start(app: AppHandle) -> Result<(), String> {
    let (a, b, c, d) = (app.clone(), app.clone(), app.clone(), app);
    install(Hooks {
        snapshot: Box::new(move || snapshot(&a)),
        act: Box::new(move |action| act(&b, action)),
        tooltip: Box::new(move |button, paused| {
            let (label, key) = super::tooltip(button, paused, &settings(&c));
            (label.to_string(), key)
        }),
        // The pill is the app's only top-level window that always exists,
        // so it hears the colour mode broadcast for the tray.
        settings_changed: Box::new(move || crate::tray_icon::refresh(&d)),
    })
}

/// Shows the pill if a reading has started. Any thread.
pub fn refresh() {
    let window = WINDOW.load(Ordering::SeqCst);
    if !window.is_null() {
        unsafe { PostMessageW(window, WM_REFRESH, 0, 0) };
    }
}

/// Shows the failure mark for a few seconds. Any thread.
pub fn failed() {
    *lock(&FAILED_AT) = Some(Instant::now());
    refresh();
}

/// Creates the window on its own thread, which pumps its messages. Once per process.
pub fn install(hooks: Hooks) -> Result<(), String> {
    HOOKS
        .set(hooks)
        .map_err(|_| "the reading pill is already running")?;
    let (ready, created) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("reading-pill".into())
        .spawn(move || unsafe {
            let window = create_window();
            let _ = ready.send(!window.is_null());
            if window.is_null() {
                return;
            }
            WINDOW.store(window, Ordering::SeqCst);
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        })
        .map_err(|e| e.to_string())?;
    match created.recv() {
        Ok(true) => Ok(()),
        _ => Err("could not create the reading pill window".into()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn settings(app: &AppHandle) -> crate::settings::Settings {
    let state: tauri::State<AppState> = app.state();
    let settings = lock(&state.settings).clone();
    settings
}

fn snapshot(app: &AppHandle) -> Snapshot {
    let hidden = Snapshot {
        stage: Stage::Hidden,
        level: 0.0,
        position: Duration::ZERO,
    };
    if !settings(app).show_pill {
        return hidden;
    }
    let state: tauri::State<AppState> = app.state();
    if let Some(peek) = state.narrator.peek() {
        let stage = Stage::of(peek.state, peek.buffered);
        if stage != Stage::Hidden {
            *lock(&FAILED_AT) = None;
            return Snapshot {
                stage,
                level: peek.level,
                position: peek.position,
            };
        }
    }
    let failed = lock(&FAILED_AT).is_some_and(|at| at.elapsed() < FAILED_FOR);
    if failed {
        Snapshot {
            stage: Stage::Failed,
            ..hidden
        }
    } else {
        hidden
    }
}

fn act(app: &AppHandle, action: Action) {
    let app = app.clone();
    // Off the pill's thread: stopping can wait on the engine.
    std::thread::spawn(move || match action {
        Action::Press(Button::Back) => crate::reader::skip(&app, false),
        Action::Press(Button::Forward) => crate::reader::skip(&app, true),
        Action::Press(Button::PlayPause) => crate::reader::toggle_pause(&app),
        Action::Press(Button::Stop) | Action::Cancel => crate::reader::trigger_stop(&app),
        Action::OpenVox => {
            *lock(&FAILED_AT) = None;
            crate::show_main(&app);
        }
    });
}

/// A shape: its size in logical pixels and its fill as 0xAARRGGBB.
#[derive(Clone, Copy)]
struct Look {
    width: f32,
    height: f32,
    fill: u32,
}

fn look(stage: Stage) -> Look {
    if stage.is_full() {
        Look {
            width: WIDTH,
            height: HEIGHT,
            fill: 0xFF00_0000 | PILL,
        }
    } else {
        Look {
            width: ORB,
            height: ORB,
            fill: 0xFF00_0000 | ORB_FILL,
        }
    }
}

/// The pill while it shows.
struct Pill {
    stage: Stage,
    previous: Stage,
    /// When the current morph began, and how long it takes.
    since: f32,
    duration: f32,
    from: Look,
    shown_at: f32,
    leaving_at: Option<f32>,
    level: f32,
    clock: String,
    hover: Option<Button>,
    /// The pointer is on the orb, and the stage it was then.
    orb_hover: Option<Stage>,
    /// Where the pointer last was over the window, in window pixels.
    pointer: Option<(f32, f32)>,
    hover_since: f32,
    pressed: Option<Button>,
    /// The mouse went down on the settled orb.
    pressed_orb: bool,
    tracking: bool,
    /// Windows' animation effects are on, so the bars and ring may move.
    motion: bool,
    /// Bottom centre of the pill on screen, in device pixels.
    anchor: (i32, i32),
    scale: f32,
    /// How far the pill has moved up to clear Inlay's, in device pixels.
    lift: f32,
    /// Where the full pill's top left was last drawn, in window pixels,
    /// and its pixels per logical pixel. For hit testing.
    origin: (f32, f32, f32),
}

impl Pill {
    fn new(stage: Stage, now: f32) -> Pill {
        let (anchor, scale) = anchor();
        Pill {
            stage,
            previous: stage,
            since: now - MORPH,
            duration: MORPH,
            from: look(stage),
            shown_at: now,
            leaving_at: None,
            level: 0.0,
            clock: "0:00".into(),
            hover: None,
            orb_hover: None,
            pointer: None,
            hover_since: now,
            pressed: None,
            pressed_orb: false,
            tracking: false,
            motion: animations_on(),
            anchor,
            scale,
            lift: 0.0,
            origin: (0.0, 0.0, scale),
        }
    }

    /// Moves to `stage`, morphing when the shape changes.
    fn go(&mut self, stage: Stage, now: f32) {
        if stage == self.stage {
            return;
        }
        // A press on the orb counts only for the stage it was made in, since
        // the orb does something else once it changes. Hover follows by
        // itself: `rehover` runs every frame.
        self.pressed_orb = false;
        if stage.is_full() == self.stage.is_full() && stage != Stage::Hidden {
            // Same shape: only the content changes.
            self.stage = stage;
            return;
        }
        // The buttons move or go, so a press held across it counts for nothing.
        self.pressed = None;
        let current = frame(self, now);
        self.from = current.look;
        self.duration = if stage.is_full() { MORPH_OPEN } else { MORPH };
        self.previous = self.stage;
        self.stage = stage;
        self.since = now;
    }

    /// Done morphing and not leaving.
    fn settled(&self, now: f32) -> bool {
        self.leaving_at.is_none()
            && now - self.since >= self.duration
            && now - self.shown_at >= FADE
    }

    /// Ready for clicks: the full pill, settled.
    fn interactive(&self, now: f32) -> bool {
        self.stage.is_full() && self.settled(now)
    }

    /// The orb names what clicking it does: the starting or failed orb, settled.
    fn orb_tip(&self, now: f32) -> bool {
        matches!(self.stage, Stage::Starting | Stage::Failed) && self.settled(now)
    }
}

/// One frame of the animation.
struct Frame {
    width: f32,
    height: f32,
    scale: f32,
    look: Look,
    /// How visible the outgoing and incoming content are, 0 to 1.
    old: f32,
    new: f32,
    alpha: f32,
}

/// Overshoots a little before settling, so shapes grow into place.
fn ease_out_back(t: f32) -> f32 {
    let (c1, c3) = (1.2, 2.2);
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

fn smooth_step(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

fn frame(pill: &Pill, now: f32) -> Frame {
    let target = look(pill.stage);
    let t = ((now - pill.since) / pill.duration).clamp(0.0, 1.0);
    let eased = smooth_step(t);
    let grow = ease_out_back(t);
    let height = pill.from.height + (target.height - pill.from.height) * grow;
    // The pill and orb are equally tall, so only the width overshoots. Never
    // narrower than tall: a collapsing pill settles into a circle, not an egg.
    let width = (pill.from.width + (target.width - pill.from.width) * grow).max(height);
    // Dip mid-morph, then grow into the new shape.
    let mut scale = 1.0 - 0.1 * (PI * t).sin();
    let appear = ((now - pill.shown_at) / FADE).clamp(0.0, 1.0);
    scale *= 0.6 + 0.4 * ease_out_back(appear);
    let mut alpha = appear;
    if let Some(leaving) = pill.leaving_at {
        let gone = ((now - leaving) / FADE).clamp(0.0, 1.0);
        scale *= 1.0 - 0.4 * gone * gone;
        alpha *= 1.0 - gone;
    }
    Frame {
        width,
        height,
        scale,
        look: Look {
            width,
            height,
            fill: mix(pill.from.fill, target.fill, eased),
        },
        // Shrinking to the orb, the content goes sooner, before the orb
        // cuts it in half. Hidden and the orb stages share a shape, so this
        // never jumps back when a reading starts mid-close.
        old: if t >= 1.0 {
            0.0
        } else {
            let fade = if pill.stage.is_full() { 0.45 } else { 0.2 };
            1.0 - (t / fade).min(1.0)
        },
        new: ((t - 0.35) / 0.55).clamp(0.0, 1.0),
        alpha,
    }
}

/// Seconds since the process started, for animation.
fn clock() -> f32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// Shows, morphs, redraws or hides the pill. Pill thread only.
fn update() {
    let Some(hooks) = HOOKS.get() else { return };
    let window = WINDOW.load(Ordering::SeqCst);
    if window.is_null() {
        return;
    }
    let snapshot = (hooks.snapshot)();
    let now = clock();
    let mut guard = lock(&PILL_STATE);
    let mut appearing = false;
    match (guard.as_mut(), snapshot.stage) {
        (None, Stage::Hidden) => return,
        (None, stage) => {
            *guard = Some(Pill::new(stage, now));
            appearing = true;
        }
        (Some(pill), Stage::Hidden) => match pill.leaving_at {
            None => {
                // Shrink back into the orb, then fade out.
                let was_full = pill.stage.is_full();
                pill.go(Stage::Hidden, now);
                pill.leaving_at = Some(now + if was_full { MORPH * 0.6 } else { 0.0 });
            }
            Some(leaving) if now - leaving >= FADE => {
                *guard = None;
                unsafe {
                    KillTimer(window, FRAME_TIMER);
                    ShowWindow(window, SW_HIDE);
                }
                return;
            }
            Some(_) => {}
        },
        (Some(pill), stage) => {
            // A new reading while shrinking away: grow back in.
            if pill.leaving_at.take().is_some() {
                pill.shown_at = now;
            }
            pill.go(stage, now);
        }
    }
    let Some(pill) = guard.as_mut() else { return };
    if MOTION_CHANGED.swap(false, Ordering::SeqCst) {
        pill.motion = animations_on();
    }
    if snapshot.stage != Stage::Hidden {
        pill.level = smooth(pill.level, snapshot.level);
        pill.clock = super::clock(snapshot.position);
    }
    follow_lift(pill, inlay_lift(pill));
    rehover(pill, now);
    let tip = tooltip(pill, hooks, now);
    let frame = frame(pill, now);
    present(window, pill, &frame, now, tip.as_ref());
    if appearing {
        unsafe {
            SetWindowPos(
                window,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            ShowWindow(window, SW_SHOWNOACTIVATE);
            SetTimer(window, FRAME_TIMER, 16, None);
        }
    }
}

/// A tooltip: what the button does, its key, the button's centre in logical
/// pixels, and how far it has faded in.
struct Tip {
    label: String,
    key: String,
    x: f32,
    opacity: f32,
}

fn tooltip(pill: &Pill, hooks: &Hooks, now: f32) -> Option<Tip> {
    let shown = now - pill.hover_since - TIP_DELAY;
    if shown < 0.0 {
        return None;
    }
    let ((label, key), x) = if let Some(button) = pill.hover.filter(|_| pill.interactive(now)) {
        (
            (hooks.tooltip)(button, pill.stage == Stage::Paused),
            button.x(),
        )
    } else if pill.orb_hover == Some(pill.stage) && pill.orb_tip(now) {
        let tip = match pill.stage {
            // Cancelling is stopping, so it shares Stop's key.
            Stage::Starting => ("Cancel".into(), (hooks.tooltip)(Button::Stop, false).1),
            _ => ("Open Vox".into(), String::new()),
        };
        (tip, WIDTH / 2.0)
    } else {
        return None;
    };
    Some(Tip {
        label,
        key,
        x,
        opacity: (shown / 0.12).min(1.0),
    })
}

/// Whether Windows' animation effects are on. Off, it asks apps for less
/// motion, as `prefers-reduced-motion` does in a browser.
fn animations_on() -> bool {
    let mut on: i32 = 1;
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut on as *mut i32).cast(),
            0,
        )
    };
    read == 0 || on != 0
}

/// The window size in device pixels at `scale`.
fn canvas_size(scale: f32) -> (i32, i32) {
    (
        (CANVAS_WIDTH * scale).ceil() as i32,
        (CANVAS_HEIGHT * scale).ceil() as i32,
    )
}

/// Draws one frame into the top-down premultiplied `pixels` of a canvas
/// sized by [`canvas_size`]. Returns the full pill's top left and pixels per
/// logical pixel, for hit testing.
fn draw(
    pixels: *mut u8,
    pill: &Pill,
    frame: &Frame,
    now: f32,
    tip: Option<&Tip>,
) -> (f32, f32, f32) {
    let s = pill.scale;
    let (width, height) = canvas_size(s);
    let canvas = Canvas::over_pixels(pixels, width, height);
    let k = s * frame.scale;
    // Whole pixels, so the hairline border stays sharp at any scale.
    let (w, h) = ((frame.width * k).round(), (frame.height * k).round());
    let bottom = height as f32 - MARGIN * s;
    let shape = Rect {
        x: ((width as f32 - w) / 2.0).round(),
        y: (bottom - frame.height * s / 2.0 - h / 2.0).round(),
        w,
        h,
    };
    let centre = (shape.x + w / 2.0, shape.y + h / 2.0);
    let radius = h / 2.0;
    // Content lays out on the full pill's grid, from the shape's top.
    let origin = ((centre.0 - WIDTH / 2.0 * k).round(), shape.y, k);
    let view = View {
        canvas: &canvas,
        origin,
        centre,
        pill,
        now,
    };

    // A soft shadow under a solid fill and a hairline.
    for step in 1..=7 {
        let grow = step as f32 * 1.7 * s;
        let shadow = Rect {
            y: shape.y + 3.0 * s,
            ..shape
        }
        .inflate(grow);
        canvas.round(shadow, radius + grow, 0x0C00_0000);
    }
    // The starting orb's ring breathes just outside it, only while the
    // shape is the round orb: it would poke out of the wider, lower pill.
    // Cancelling fades it with the orb.
    let ring = if pill.stage == Stage::Starting {
        frame.new
    } else if pill.stage == Stage::Hidden && pill.previous == Stage::Starting {
        frame.old
    } else {
        0.0
    };
    if ring > 0.0 && frame.width <= ORB + 0.5 {
        view.ring(ring);
    }
    canvas.round(shape, radius, frame.look.fill);
    canvas.outline(shape, radius, 0xFF00_0000 | BORDER, hairline(s));

    canvas.clip_round(shape, radius);
    if frame.old > 0.0 {
        view.content(pill.previous, frame.old);
    }
    view.content(pill.stage, frame.new);
    canvas.reset_clip();

    if let Some(tip) = tip {
        view.tip(tip, width as f32, s);
    }
    origin
}

/// A 1 logical px line in whole device pixels: 1 px up to 199 %, as browsers draw it.
fn hairline(scale: f32) -> f32 {
    scale.floor().max(1.0)
}

/// Draws a stage's content.
struct View<'a> {
    canvas: &'a Canvas,
    /// The full pill's top left and pixels per logical pixel.
    origin: (f32, f32, f32),
    /// The shape's centre, for the orb's content.
    centre: (f32, f32),
    pill: &'a Pill,
    now: f32,
}

impl View<'_> {
    /// A point on the full pill's grid.
    fn at(&self, x: f32, y: f32) -> (f32, f32) {
        let (left, top, k) = self.origin;
        (left + x * k, top + y * k)
    }

    /// The starting orb's ring, 5 px outside it, breathing in and out.
    fn ring(&self, opacity: f32) {
        let k = self.origin.2;
        // Still, it rests full size and fully drawn, as the design's ring
        // does with no animation.
        let (scale, strength) = if self.pill.motion {
            let breathe = 0.5 - 0.5 * (TAU * self.now / 1.6).cos();
            (0.92 + 0.08 * breathe, 0.2 + 0.7 * breathe)
        } else {
            (1.0, 1.0)
        };
        self.canvas.arc(
            self.centre,
            (ORB / 2.0 + RING - 1.0) * scale * k,
            (0.0, 360.0),
            alpha(ACCENT, strength * opacity),
            2.0 * k,
        );
    }

    fn content(&self, stage: Stage, opacity: f32) {
        if opacity <= 0.0 {
            return;
        }
        let k = self.origin.2;
        let canvas = self.canvas;
        match stage {
            Stage::Hidden => {}
            // Vox's mark: four rounded bars.
            Stage::Starting => {
                let (x, y) = self.centre;
                for (left, top, tall) in [
                    (1.5, 6.0, 4.0),
                    (5.1, 3.0, 10.0),
                    (8.7, 1.0, 14.0),
                    (12.3, 5.0, 6.0),
                ] {
                    let bar = Rect {
                        x: x + (left - 8.0) * k,
                        y: y + (top - 8.0) * k,
                        w: 2.2 * k,
                        h: tall * k,
                    };
                    canvas.round(bar, 1.1 * k, alpha(INK, opacity));
                }
            }
            Stage::Failed => {
                let (x, y) = self.centre;
                let colour = alpha(ORANGE, opacity);
                canvas.lines(&[(x, y - 6.0 * k), (x, y + 1.5 * k)], colour, 2.4 * k);
                canvas.circle((x, y + 5.5 * k), 1.4 * k, colour);
            }
            Stage::Playing | Stage::Paused | Stage::CatchingUp => self.full(stage, opacity),
        }
    }

    fn full(&self, stage: Stage, opacity: f32) {
        let k = self.origin.2;
        let canvas = self.canvas;
        let motion = self.pill.motion;
        // Waiting for audio dims the bars as well as lowering them.
        let bars = if stage == Stage::CatchingUp {
            FAINT
        } else {
            ACCENT
        };
        for i in 0..BARS {
            let tall = bar_height(stage, self.pill.level, self.now, i, motion) * k;
            let (x, y) = self.at(BARS_LEFT + i as f32 * BAR_PITCH, MIDDLE);
            let bar = Rect {
                x,
                y: y - tall / 2.0,
                w: BAR_WIDTH * k,
                h: tall,
            };
            canvas.round(bar, BAR_WIDTH / 2.0 * k, alpha(bars, opacity));
        }

        // The time blinks while paused, unless Windows asks for less motion.
        let blink = if motion && stage == Stage::Paused && self.now.rem_euclid(1.4) >= 0.7 {
            0.35
        } else {
            1.0
        };
        let (x, y) = self.at(TIME_LEFT, 0.0);
        let area = Rect {
            x,
            y,
            w: TIME_WIDTH * k,
            h: HEIGHT * k,
        };
        canvas.text(
            &self.pill.clock,
            area,
            12.0 * k,
            false,
            true,
            alpha(MUTED, opacity * blink),
        );

        for button in Button::ALL {
            let centre = self.at(button.x(), MIDDLE);
            let hovered = self.pill.hover == Some(button);
            if hovered {
                canvas.circle(centre, BUTTON / 2.0 * k, alpha(HOVER, opacity));
            }
            let pressed = hovered && self.pill.pressed == Some(button);
            let shrink = if pressed { 0.88 } else { 1.0 };
            self.icon(
                button,
                stage == Stage::Paused,
                centre,
                shrink * k,
                alpha(INK, opacity),
            );
        }
        // A hairline on whole pixels, like the border.
        let (x, top) = self.at(SEPARATOR_X, MIDDLE - 8.0);
        let line = hairline(self.pill.scale);
        let separator = Rect {
            x: (x - line / 2.0).round(),
            y: top,
            w: line,
            h: 16.0 * k,
        };
        canvas.round(separator, line / 2.0, alpha(BORDER, opacity));
    }

    /// A button's icon, drawn on the design's 16-unit grid, `u` pixels a unit.
    /// The seek icons are 18 px; the rest are 16.
    fn icon(&self, button: Button, paused: bool, (cx, cy): (f32, f32), u: f32, colour: u32) {
        let canvas = self.canvas;
        let p = |x: f32, y: f32| (cx + (x - 8.0) * u, cy + (y - 8.0) * u);
        let rect = |x: f32, y: f32, w: f32, h: f32| {
            let (left, top) = p(x, y);
            Rect {
                x: left,
                y: top,
                w: w * u,
                h: h * u,
            }
        };
        match button {
            Button::PlayPause if paused => {
                // A triangle with softened corners: filled, then stroked round.
                let points = [p(5.1, 3.1), p(13.4, 8.0), p(5.1, 12.9)];
                canvas.polygon(&points, colour);
                canvas.lines(
                    &[points[0], points[1], points[2], points[0]],
                    colour,
                    1.2 * u,
                );
            }
            Button::PlayPause => {
                canvas.round(rect(3.5, 2.5, 3.2, 11.0), 1.2 * u, colour);
                canvas.round(rect(9.3, 2.5, 3.2, 11.0), 1.2 * u, colour);
            }
            Button::Stop => canvas.round(rect(3.5, 3.5, 9.0, 9.0), 2.0 * u, colour),
            Button::Back | Button::Forward => {
                // A circular arrow round a small 5. Back's arrow points
                // anticlockwise; forward is its mirror image.
                let u = u * 18.0 / 16.0;
                let flip = if button == Button::Back { 1.0 } else { -1.0 };
                let p = |x: f32, y: f32| (cx + (x - 8.0) * u * flip, cy + (y - 8.0) * u);
                let width = 1.3 * u;
                canvas.arc(p(8.0, 8.6), 6.0 * u, (270.0, 288.4 * flip), colour, width);
                canvas.lines(&[p(10.1, 0.7), p(8.0, 2.6), p(10.1, 4.5)], colour, width);
                // Centred on the arc, nudged up for the font's low digits.
                let middle = cy + (8.6 - 0.4 - 8.0) * u;
                let area = Rect {
                    x: cx - 6.0 * u,
                    y: middle - 4.0 * u,
                    w: 12.0 * u,
                    h: 8.0 * u,
                };
                canvas.text("5", area, 6.4 * u, true, true, colour);
            }
        }
    }

    /// The tooltip, above the pill and centred on its button.
    fn tip(&self, tip: &Tip, canvas_width: f32, s: f32) {
        let canvas = self.canvas;
        let size = 12.0 * s;
        let label = canvas.text_width(&tip.label, size, false);
        let key = if tip.key.is_empty() {
            0.0
        } else {
            canvas.text_width(&tip.key, size, false)
        };
        let gap = if key > 0.0 { 6.0 * s } else { 0.0 };
        let pad = 9.0 * s;
        // Whole pixels, so its hairline border stays sharp.
        let w = (pad + label + gap + key + pad).round();
        let h = (24.0 * s).round();
        let (x, _) = self.at(tip.x, 0.0);
        // Not `clamp`: a tooltip wider than the window would make it panic.
        let left = (x - w / 2.0).min(canvas_width - 4.0 * s - w).max(4.0 * s);
        let area = Rect {
            x: left.round(),
            y: (self.origin.1 - 8.0 * s - h).round(),
            w,
            h,
        };
        canvas.round(area, 6.0 * s, alpha(TIP, tip.opacity));
        canvas.outline(area, 6.0 * s, alpha(BORDER, tip.opacity), hairline(s));
        let text = |x: f32, w: f32, text: &str, rgb: u32| {
            let area = Rect {
                x,
                w: w + 2.0 * s,
                ..area
            };
            canvas.text(text, area, size, false, false, alpha(rgb, tip.opacity));
        };
        text(area.x + pad, label, &tip.label, INK);
        if key > 0.0 {
            text(area.x + pad + label + gap, key, &tip.key, FAINT);
        }
    }
}

/// Bottom centre of the work area on the monitor being read from, and its
/// pixels per logical pixel.
fn anchor() -> ((i32, i32), f32) {
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let (mut dpi_x, mut dpi_y) = (96, 96);
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(monitor, &mut info);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    }
    let scale = dpi_x.max(96) as f32 / 96.0;
    let work = info.rcWork;
    let bottom = work.bottom - (ABOVE_TASKBAR * scale).round() as i32;
    (((work.left + work.right) / 2, bottom), scale)
}

/// How far up to move so this pill sits above Inlay's, if Inlay's shows
/// in the same place.
fn inlay_lift(pill: &Pill) -> f32 {
    let class: Vec<u16> = "InlayPill\0".encode_utf16().collect();
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        let inlay = FindWindowW(class.as_ptr(), null());
        if inlay.is_null() || IsWindowVisible(inlay) == 0 || GetWindowRect(inlay, &mut rect) == 0 {
            return 0.0;
        }
    }
    let s = pill.scale;
    let (x, bottom) = pill.anchor;
    let half = (WIDTH / 2.0 * s) as i32;
    let overlaps =
        rect.left < x + half && rect.right > x - half && rect.bottom > bottom - (HEIGHT * s) as i32;
    if !overlaps {
        return 0.0;
    }
    // Inlay's window has a 16 px margin round its pill. Leave a gap of 10.
    let inlay_top = rect.top as f32 + MARGIN * s;
    (bottom as f32 - (inlay_top - 10.0 * s)).max(0.0)
}

/// Draws a frame and puts it on screen.
fn present(window: HWND, pill: &mut Pill, frame: &Frame, now: f32, tip: Option<&Tip>) {
    let (width, height) = canvas_size(pill.scale);
    unsafe {
        let screen = GetDC(null_mut());
        let memory = CreateCompatibleDC(screen);
        let mut header: BITMAPINFO = std::mem::zeroed();
        header.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(memory, &header, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(memory);
            ReleaseDC(null_mut(), screen);
            return;
        }
        let pixels = bits.cast::<u8>();
        std::ptr::write_bytes(pixels, 0, (width * height * 4) as usize);
        let previous = SelectObject(memory, bitmap);
        pill.origin = draw(pixels, pill, frame, now, tip);

        let (centre, bottom) = pill.anchor;
        let position = POINT {
            x: centre - width / 2,
            y: bottom + (MARGIN * pill.scale).round() as i32 - height - pill.lift.round() as i32,
        };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (frame.alpha * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            window, screen, &position, &size, memory, &source, 0, &blend, ULW_ALPHA,
        );
        SelectObject(memory, previous);
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(null_mut(), screen);
    }
}

unsafe fn create_window() -> HWND {
    super::canvas::start();
    let class_name: Vec<u16> = "VoxPill\0".encode_utf16().collect();
    let title: Vec<u16> = "Vox reading\0".encode_utf16().collect();
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..std::mem::zeroed()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    }
}

/// The client point in `lparam`, in window pixels.
fn point(lparam: LPARAM) -> (f32, f32) {
    let x = (lparam & 0xFFFF) as i16 as f32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

/// The button under a window point, if the pill takes clicks now.
fn hit(pill: &Pill, (x, y): (f32, f32), now: f32) -> Option<Button> {
    if !pill.interactive(now) {
        return None;
    }
    let (left, top, k) = pill.origin;
    button_at((x - left) / k, (y - top) / k)
}

/// Whether a window point is on the orb, or the starting orb's ring.
fn on_orb(pill: &Pill, (x, y): (f32, f32)) -> bool {
    let (left, top, k) = pill.origin;
    let (cx, cy) = (left + WIDTH / 2.0 * k, top + ORB / 2.0 * k);
    let ring = if pill.stage == Stage::Starting {
        RING
    } else {
        0.0
    };
    (x - cx).hypot(y - cy) <= (ORB / 2.0 + ring) * k
}

/// The mouse went down at a window point.
fn press(pill: &mut Pill, at: (f32, f32), now: f32) {
    pill.pressed = hit(pill, at, now);
    pill.pressed_orb = pill.orb_tip(now) && on_orb(pill, at);
}

/// The mouse came up at a window point: what that click asks for, if it
/// began and ended on the same button, or on the settled orb.
fn release(pill: &mut Pill, at: (f32, f32), now: f32) -> Option<Action> {
    let over = hit(pill, at, now);
    let on_the_orb = std::mem::take(&mut pill.pressed_orb) && pill.orb_tip(now) && on_orb(pill, at);
    if let Some(button) = pill.pressed.take().filter(|&b| Some(b) == over) {
        // The tooltip hides, then names the new state.
        pill.hover_since = now;
        Some(Action::Press(button))
    } else if on_the_orb {
        // Its tooltip hides briefly.
        pill.hover_since = now;
        match pill.stage {
            Stage::Starting => Some(Action::Cancel),
            Stage::Failed => Some(Action::OpenVox),
            _ => None,
        }
    } else {
        None
    }
}

/// Eases the pill up towards `target` to clear Inlay's.
fn follow_lift(pill: &mut Pill, target: f32) {
    let was = pill.lift.round();
    pill.lift += (target - pill.lift) * 0.25;
    if pill.lift.round() != was {
        // The window moved under the pointer, so where it was means nothing
        // until Windows reports it again.
        pill.pointer = None;
    }
}

/// What the pointer is over, from where it last was. It runs on every move
/// and every frame, so hover follows stage changes and morphs while the mouse
/// is still. A tooltip waits its delay again only when what's under the
/// pointer changes, or the orb's stage does.
fn rehover(pill: &mut Pill, now: f32) {
    let (over, orb) = match pill.pointer {
        Some(at) => (
            hit(pill, at, now),
            (pill.orb_tip(now) && on_orb(pill, at)).then_some(pill.stage),
        ),
        None => (None, None),
    };
    if over != pill.hover || orb != pill.orb_hover {
        pill.hover = over;
        pill.orb_hover = orb;
        pill.hover_since = now;
    }
}

fn mouse(window: HWND, message: u32, lparam: LPARAM) {
    let now = clock();
    let mut guard = lock(&PILL_STATE);
    let Some(pill) = guard.as_mut() else { return };
    let at = point(lparam);
    let mut action = None;
    match message {
        WM_MOUSEMOVE => {
            pill.pointer = Some(at);
            rehover(pill, now);
            if !pill.tracking {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                pill.tracking = unsafe { TrackMouseEvent(&mut track) } != 0;
            }
        }
        WM_MOUSELEAVE => {
            pill.tracking = false;
            pill.pointer = None;
            rehover(pill, now);
            pill.pressed = None;
            pill.pressed_orb = false;
        }
        WM_LBUTTONDOWN => {
            // A click can come with no move before it, as after the window moves.
            pill.pointer = Some(at);
            rehover(pill, now);
            press(pill, at, now);
        }
        WM_LBUTTONUP => action = release(pill, at, now),
        _ => {}
    }
    drop(guard);
    if let (Some(action), Some(hooks)) = (action, HOOKS.get()) {
        (hooks.act)(action);
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TIMER | WM_REFRESH => {
            update();
            0
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP => {
            mouse(window, message, lparam);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_SETTINGCHANGE => {
            // Read on the next frame, outside this sent message.
            MOTION_CHANGED.store(true, Ordering::SeqCst);
            if let Some(hooks) = HOOKS.get() {
                (hooks.settings_changed)();
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::GdiPlus::{
        GdipCreateBitmapFromScan0, GdipDisposeImage, GdipSaveImageToFile,
    };

    /// A settled pill at `stage`, drawn at twice 96 DPI.
    fn settled(stage: Stage, now: f32) -> Pill {
        let mut pill = Pill::new(stage, now);
        pill.scale = 2.0;
        pill.shown_at = now - 1.0;
        pill.level = 0.8;
        pill.clock = "0:12".into();
        pill
    }

    fn render(pill: &mut Pill, now: f32, tip: Option<&Tip>) -> (Vec<u8>, i32, i32) {
        let (width, height) = canvas_size(pill.scale);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let frame = frame(pill, now);
        pill.origin = draw(pixels.as_mut_ptr(), pill, &frame, now, tip);
        (pixels, width, height)
    }

    fn alpha_at(pixels: &[u8], width: i32, (x, y): (f32, f32)) -> u8 {
        pixels[((y as i32 * width + x as i32) * 4 + 3) as usize]
    }

    #[test]
    fn the_full_pill_is_opaque_and_the_tip_space_lets_clicks_through() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        let (pixels, width, _) = render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        for button in Button::ALL {
            let at = (left + button.x() * k, top + MIDDLE * k);
            assert_eq!(alpha_at(&pixels, width, at), 255, "{button:?}");
        }
        // Above the pill, where a tooltip would go, nothing is drawn.
        let above = (width as f32 / 2.0, top - 20.0 * k);
        assert_eq!(alpha_at(&pixels, width, above), 0);
    }

    #[test]
    fn clicks_find_buttons_where_they_are_drawn() {
        let now = 10.0;
        let mut pill = settled(Stage::Paused, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        for button in Button::ALL {
            let at = (left + button.x() * k, top + MIDDLE * k);
            assert_eq!(hit(&pill, at, now), Some(button));
        }
        assert_eq!(hit(&pill, (left + 30.0 * k, top + 10.0 * k), now), None);
        // Mid-morph, nothing takes clicks yet.
        pill.go(Stage::Starting, now);
        assert_eq!(
            hit(&pill, (left + Button::Stop.x() * k, top + MIDDLE * k), now),
            None
        );
    }

    /// The pill's opaque run along its middle row, in device pixels.
    fn drawn_width(scale: f32) -> usize {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        pill.scale = scale;
        let (pixels, width, _) = render(&mut pill, now, None);
        let (_, top, k) = pill.origin;
        let y = (top + MIDDLE * k) as i32;
        (0..width)
            .filter(|&x| alpha_at(&pixels, width, (x as f32, y as f32)) > 128)
            .count()
    }

    #[test]
    fn the_pill_is_195_by_40_and_scales_with_dpi() {
        assert_eq!(drawn_width(1.0), 195);
        assert_eq!(drawn_width(1.5), 293);
        assert_eq!(drawn_width(2.0), 390);
    }

    #[test]
    fn the_time_slot_fits_the_longest_time() {
        let mut pixels = vec![0u8; 4];
        let canvas = Canvas::over_pixels(pixels.as_mut_ptr(), 1, 1);
        // Segoe UI's digits share one width, so "00:00" is as wide as any m:ss
        // up to 99:59.
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let width = canvas.text_width("00:00", 12.0 * scale, false);
            assert!(width <= TIME_WIDTH * scale, "{scale}: {width}");
        }
        assert_eq!(
            canvas.text_width("10:00", 12.0, false),
            canvas.text_width("88:88", 12.0, false)
        );
    }

    fn fake_hooks() -> Hooks {
        Hooks {
            snapshot: Box::new(|| Snapshot {
                stage: Stage::Hidden,
                level: 0.0,
                position: Duration::ZERO,
            }),
            act: Box::new(|_| {}),
            tooltip: Box::new(|button, _| match button {
                Button::Stop => ("Stop".into(), "Ctrl+Alt+S".into()),
                _ => ("Other".into(), "Key".into()),
            }),
            settings_changed: Box::new(|| {}),
        }
    }

    #[test]
    fn the_orb_says_what_a_click_does() {
        let hooks = fake_hooks();
        let now = 10.0;
        let later = now + 1.0;
        let tip = |pill: &Pill, at: f32| tooltip(pill, &hooks, at).map(|t| (t.label, t.key, t.x));

        let mut starting = settled(Stage::Starting, now);
        starting.orb_hover = Some(Stage::Starting);
        assert_eq!(
            tip(&starting, later),
            Some(("Cancel".into(), "Ctrl+Alt+S".into(), WIDTH / 2.0))
        );
        let mut failed = settled(Stage::Failed, now);
        failed.orb_hover = Some(Stage::Failed);
        assert_eq!(
            tip(&failed, later),
            Some(("Open Vox".into(), String::new(), WIDTH / 2.0))
        );
        // Not before the hover delay, and not once it opens into the pill.
        assert_eq!(tip(&failed, now + TIP_DELAY / 2.0), None);
        starting.go(Stage::Playing, later);
        assert_eq!(tip(&starting, later + 2.0), None);
    }

    #[test]
    fn a_button_click_never_lands_on_the_orb() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        let back = (left + Button::Back.x() * k, top + MIDDLE * k);
        // A new reading collapses the pill into the starting orb. The orb
        // now covers Back, but a click there mid-collapse does nothing.
        press(&mut pill, back, now);
        pill.go(Stage::Starting, now + 0.05);
        assert_eq!(release(&mut pill, back, now + 0.1), None);
        // Pressed during the collapse, released once the orb settles: nothing.
        press(&mut pill, back, now + 0.1);
        assert_eq!(release(&mut pill, back, now + 1.0), None);
        // A press and release on the settled orb cancels.
        press(&mut pill, back, now + 1.0);
        assert_eq!(release(&mut pill, back, now + 1.1), Some(Action::Cancel));
        // Its tooltip hides briefly.
        assert_eq!(pill.hover_since, now + 1.1);
        // A press on the starting orb doesn't open Vox if it fails meanwhile.
        press(&mut pill, back, now + 1.2);
        pill.go(Stage::Failed, now + 1.3);
        assert_eq!(release(&mut pill, back, now + 1.4), None);
        press(&mut pill, back, now + 1.5);
        assert_eq!(release(&mut pill, back, now + 1.6), Some(Action::OpenVox));
        // A drag from elsewhere released on the orb does nothing.
        press(&mut pill, (left - 5.0 * k, top), now + 1.7);
        assert_eq!(release(&mut pill, back, now + 1.8), None);
    }

    #[test]
    fn a_press_held_while_the_pill_closes_and_reopens_does_nothing() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        let stop = (left + Button::Stop.x() * k, top + MIDDLE * k);
        press(&mut pill, stop, now);
        pill.go(Stage::Starting, now + 0.1);
        pill.go(Stage::Playing, now + 1.0);
        assert_eq!(release(&mut pill, stop, now + 2.0), None);
    }

    #[test]
    fn collapsing_stays_round() {
        let now = 10.0;
        for stage in [Stage::Starting, Stage::Failed, Stage::Hidden] {
            let mut pill = settled(Stage::Playing, now);
            pill.go(stage, now);
            // It narrows into the orb without overshooting into an egg and
            // widening again.
            let mut last = WIDTH;
            for step in 0..=40 {
                let f = frame(&pill, now + step as f32 * 0.01);
                assert!(f.width <= last, "{stage:?} {step}: {}", f.width);
                last = f.width;
            }
            assert_eq!(last, ORB);
        }
    }

    #[test]
    fn hover_follows_the_stage_while_the_mouse_is_still() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        pill.pointer = Some((left + Button::Stop.x() * k, top + MIDDLE * k));
        rehover(&mut pill, now);
        assert_eq!(pill.hover, Some(Button::Stop));
        // Waiting for audio and back keeps the tooltip up.
        pill.go(Stage::CatchingUp, now + 1.0);
        rehover(&mut pill, now + 1.0);
        pill.go(Stage::Playing, now + 1.2);
        rehover(&mut pill, now + 1.2);
        assert_eq!((pill.hover, pill.hover_since), (Some(Button::Stop), now));
        // Collapsing to the orb drops it; reopening finds Stop again.
        pill.go(Stage::Starting, now + 2.0);
        rehover(&mut pill, now + 2.0);
        assert_eq!(pill.hover, None);
        pill.go(Stage::Playing, now + 3.0);
        rehover(&mut pill, now + 4.0);
        assert_eq!(
            (pill.hover, pill.hover_since),
            (Some(Button::Stop), now + 4.0)
        );
    }

    #[test]
    fn a_parked_pointer_lights_nothing_while_the_pill_opens_or_once_it_leaves() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        pill.pointer = Some((left + Button::Back.x() * k, top + MIDDLE * k));
        let mut opening = settled(Stage::Starting, now);
        opening.origin = pill.origin;
        opening.pointer = pill.pointer;
        opening.go(Stage::Playing, now);
        rehover(&mut opening, now + MORPH_OPEN / 2.0);
        assert_eq!((opening.hover, opening.orb_hover), (None, None));
        rehover(&mut pill, now);
        assert_eq!(pill.hover, Some(Button::Back));
        pill.pointer = None;
        rehover(&mut pill, now);
        assert_eq!((pill.hover, pill.orb_hover), (None, None));
    }

    #[test]
    fn the_orb_names_itself_only_once_it_has_grown_in() {
        let now = 10.0;
        for stage in [Stage::Starting, Stage::Failed] {
            let mut pill = settled(stage, now);
            render(&mut pill, now, None);
            let (left, top, k) = pill.origin;
            pill.pointer = Some((left + WIDTH / 2.0 * k, top + MIDDLE * k));
            // It pops up under a parked pointer.
            pill.shown_at = now;
            rehover(&mut pill, now + FADE / 2.0);
            assert_eq!(pill.orb_hover, None, "{stage:?}");
            let grown = now + FADE + 0.01;
            rehover(&mut pill, grown);
            assert_eq!(pill.orb_hover, Some(stage));
            assert_eq!(pill.hover_since, grown);
        }
        // Or a new reading collapses the pill into the orb under it.
        let mut pill = settled(Stage::Playing, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        pill.pointer = Some((left + WIDTH / 2.0 * k, top + MIDDLE * k));
        rehover(&mut pill, now);
        assert_eq!(pill.hover, Some(Button::Back));
        pill.go(Stage::Starting, now);
        rehover(&mut pill, now + MORPH / 2.0);
        assert_eq!((pill.hover, pill.orb_hover), (None, None));
        let settled_at = now + MORPH + 0.01;
        rehover(&mut pill, settled_at);
        assert_eq!(pill.orb_hover, Some(Stage::Starting));
        assert_eq!(pill.hover_since, settled_at);
    }

    #[test]
    fn moving_to_clear_inlay_forgets_the_pointer() {
        let mut pill = settled(Stage::Playing, 10.0);
        pill.pointer = Some((50.0, 50.0));
        follow_lift(&mut pill, 0.0);
        assert!(pill.pointer.is_some());
        // Less than half a pixel: the window doesn't move.
        follow_lift(&mut pill, 1.0);
        assert!(pill.pointer.is_some());
        follow_lift(&mut pill, 60.0);
        assert_eq!(pill.pointer, None);
    }

    #[test]
    fn the_orb_hover_shrinks_with_the_orb_when_a_reading_fails() {
        let now = 10.0;
        let mut pill = settled(Stage::Starting, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        // On the ring, 22 px out: the starting orb's, not the failed one's.
        pill.pointer = Some((left + WIDTH / 2.0 * k + 22.0 * k, top + MIDDLE * k));
        rehover(&mut pill, now);
        assert_eq!(pill.orb_hover, Some(Stage::Starting));
        pill.go(Stage::Failed, now + 1.0);
        rehover(&mut pill, now + 1.0);
        assert_eq!(pill.orb_hover, None);
    }

    #[test]
    fn closing_content_never_comes_back() {
        // Stop, then a new reading while the pill is still closing.
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        pill.go(Stage::Hidden, now);
        let mut last = 1.0;
        for step in 0..40 {
            let at = now + step as f32 * 0.01;
            if step == 15 {
                pill.go(Stage::Starting, at);
            }
            let old = frame(&pill, at).old;
            assert!(old <= last, "{at}: {old} after {last}");
            last = old;
        }
    }

    #[test]
    fn the_breathing_ring_counts_as_the_orb() {
        let now = 10.0;
        let mut pill = settled(Stage::Starting, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        let ring = (
            left + WIDTH / 2.0 * k,
            top + MIDDLE * k - (ORB / 2.0 + RING - 1.0) * k,
        );
        assert!(on_orb(&pill, ring));
        pill.go(Stage::Failed, now);
        assert!(!on_orb(&pill, ring));
    }

    #[test]
    fn hairlines_stay_one_pixel_until_double_scale() {
        assert_eq!(hairline(1.0), 1.0);
        assert_eq!(hairline(1.25), 1.0);
        assert_eq!(hairline(1.5), 1.0);
        assert_eq!(hairline(2.0), 2.0);
    }

    #[test]
    fn the_orb_hover_is_where_the_orb_is_drawn() {
        let now = 10.0;
        let mut pill = settled(Stage::Starting, now);
        render(&mut pill, now, None);
        let (left, top, k) = pill.origin;
        let centre = (left + WIDTH / 2.0 * k, top + MIDDLE * k);
        assert!(on_orb(&pill, centre));
        assert!(!on_orb(&pill, (centre.0 + ORB * k, centre.1)));
    }

    #[test]
    fn a_tooltip_wider_than_the_window_still_draws() {
        let now = 10.0;
        let mut pill = settled(Stage::Paused, now);
        pill.hover = Some(Button::PlayPause);
        let tip = Tip {
            label: "Resume".into(),
            key: "Ctrl+Alt+Shift+Super+PrintScreen+Ctrl+Alt+Shift+Super".into(),
            x: Button::PlayPause.x(),
            opacity: 1.0,
        };
        render(&mut pill, now, Some(&tip));
    }

    #[test]
    fn leaving_shrinks_into_the_orb_and_fades() {
        let now = 10.0;
        let mut pill = settled(Stage::Playing, now);
        pill.go(Stage::Hidden, now);
        pill.leaving_at = Some(now + MORPH * 0.6);
        let middle = frame(&pill, now + MORPH * 0.6);
        assert!(middle.width < WIDTH && middle.alpha == 1.0);
        let gone = frame(&pill, now + MORPH * 0.6 + FADE);
        assert!(gone.alpha < 0.001, "{}", gone.alpha);
        assert!((gone.width - ORB).abs() < 0.01, "{}", gone.width);
    }

    /// Writes PNGs of each state to `VOX_PILL_SHOTS`, for the PR.
    #[test]
    #[ignore = "writes images; set VOX_PILL_SHOTS"]
    fn render_each_state() {
        let dir = std::env::var("VOX_PILL_SHOTS").expect("VOX_PILL_SHOTS");
        let now = 10.0;
        let tip = Tip {
            label: "Back 5 s".into(),
            key: "Ctrl+Alt+←".into(),
            x: Button::Back.x(),
            opacity: 1.0,
        };
        let cancel = Tip {
            label: "Cancel".into(),
            key: "Ctrl+Alt+S".into(),
            x: WIDTH / 2.0,
            opacity: 1.0,
        };
        let open = Tip {
            label: "Open Vox".into(),
            key: String::new(),
            x: WIDTH / 2.0,
            opacity: 1.0,
        };
        let pause = Tip {
            label: "Pause".into(),
            key: "Ctrl+Alt+R".into(),
            x: Button::PlayPause.x(),
            opacity: 1.0,
        };
        let mut morphing = settled(Stage::Starting, now);
        morphing.go(Stage::Playing, now);
        let mut early = settled(Stage::Starting, now);
        early.go(Stage::Playing, now);
        let mut collapsing = settled(Stage::Playing, now);
        collapsing.go(Stage::Starting, now);
        let mut leaving = settled(Stage::Playing, now);
        leaving.go(Stage::Hidden, now);
        leaving.leaving_at = Some(now + MORPH * 0.6);
        let mut hovered = settled(Stage::Playing, now);
        hovered.hover = Some(Button::Back);
        let mut hovered_pause = settled(Stage::Playing, now);
        hovered_pause.hover = Some(Button::PlayPause);
        let still = |stage| {
            let mut pill = settled(stage, now);
            pill.motion = false;
            pill
        };
        let at_scale = |scale| {
            let mut pill = settled(Stage::Playing, now);
            pill.scale = scale;
            pill
        };
        let shots: Vec<(&str, Pill, f32, Option<&Tip>)> = vec![
            ("0-playing-100", at_scale(1.0), now, None),
            ("0-playing-125", at_scale(1.25), now, None),
            ("0-playing-150", at_scale(1.5), now, None),
            (
                "1-starting",
                settled(Stage::Starting, now),
                now,
                Some(&cancel),
            ),
            ("2-opening", morphing, now + MORPH_OPEN * 0.45, None),
            ("2-opening-early", early, now + MORPH_OPEN * 0.1, None),
            ("3-playing", hovered_pause, now, Some(&pause)),
            ("4-paused", settled(Stage::Paused, now), now, None),
            ("5-catching-up", settled(Stage::CatchingUp, now), now, None),
            ("6-hover", hovered, now, Some(&tip)),
            ("7-failed", settled(Stage::Failed, now), now, Some(&open)),
            ("8-leaving", leaving, now + MORPH * 0.4, None),
            ("8-collapsing", collapsing, now + MORPH * 0.65, None),
            ("9-still-playing", still(Stage::Playing), now, None),
            ("9-still-catching-up", still(Stage::CatchingUp), now, None),
            ("9-still-paused", still(Stage::Paused), now, None),
            ("9-still-starting", still(Stage::Starting), now, None),
        ];
        // PNG's encoder in GDI+.
        let png = windows_sys::core::GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
        for (name, mut pill, at, tip) in shots {
            let (mut pixels, width, height) = render(&mut pill, at, tip);
            let path: Vec<u16> = format!("{dir}\\{name}.png\0").encode_utf16().collect();
            unsafe {
                let mut bitmap = null_mut();
                GdipCreateBitmapFromScan0(
                    width,
                    height,
                    width * 4,
                    0xE200B,
                    pixels.as_mut_ptr(),
                    &mut bitmap,
                );
                let status = GdipSaveImageToFile(bitmap.cast(), path.as_ptr(), &png, null());
                GdipDisposeImage(bitmap.cast());
                assert_eq!(status, 0, "{name}");
            }
        }
    }
}

/// Tests that put the pill on the real desktop and click it with the mouse.
/// They move the pointer, so run them only when nobody is using the machine.
#[cfg(test)]
mod desktop_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEINPUT,
    };

    fn click() {
        let input = |flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let inputs = [input(MOUSEEVENTF_LEFTDOWN), input(MOUSEEVENTF_LEFTUP)];
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
    }

    #[test]
    #[ignore = "shows the pill on the desktop and clicks it with the real mouse"]
    fn clicking_the_pill_presses_buttons_without_taking_focus() {
        let showing = Arc::new(AtomicBool::new(true));
        let pressed = Arc::new(Mutex::new(Vec::new()));
        let (s, p) = (showing.clone(), pressed.clone());
        install(Hooks {
            snapshot: Box::new(move || Snapshot {
                stage: if s.load(Ordering::SeqCst) {
                    Stage::Playing
                } else {
                    Stage::Hidden
                },
                level: 0.6,
                position: Duration::from_secs(12),
            }),
            act: Box::new(move |action| lock(&p).push(action)),
            tooltip: Box::new(|_, _| ("Pause".into(), "Right Ctrl".into())),
            settings_changed: Box::new(|| {}),
        })
        .unwrap();
        let foreground = unsafe { GetForegroundWindow() };
        refresh();
        std::thread::sleep(Duration::from_millis(800));
        let window = WINDOW.load(Ordering::SeqCst);
        assert_ne!(unsafe { IsWindowVisible(window) }, 0, "the pill shows");

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe { GetWindowRect(window, &mut rect) };
        let (left, top, k) = lock(&PILL_STATE).as_ref().unwrap().origin;
        let mut cursor = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut cursor) };
        for button in [Button::PlayPause, Button::Forward] {
            let x = rect.left + (left + button.x() * k) as i32;
            let y = rect.top + (top + MIDDLE * k) as i32;
            unsafe { SetCursorPos(x, y) };
            std::thread::sleep(Duration::from_millis(150));
            click();
            std::thread::sleep(Duration::from_millis(300));
        }
        // Hover the back button long enough for its tooltip, for a screenshot.
        let x = rect.left + (left + Button::Back.x() * k) as i32;
        unsafe { SetCursorPos(x, rect.top + (top + MIDDLE * k) as i32) };
        std::thread::sleep(Duration::from_millis(900));
        if let Ok(dir) = std::env::var("VOX_PILL_SHOTS") {
            screenshot(rect, &format!("{dir}\\desktop-hover.png"));
        }
        unsafe { SetCursorPos(cursor.x, cursor.y) };

        assert_eq!(
            *lock(&pressed),
            [
                Action::Press(Button::PlayPause),
                Action::Press(Button::Forward)
            ]
        );
        assert_eq!(
            unsafe { GetForegroundWindow() },
            foreground,
            "focus stays put"
        );

        showing.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(unsafe { IsWindowVisible(window) }, 0, "the pill hides");
    }

    /// Saves the screen inside `rect` as a PNG.
    fn screenshot(rect: RECT, path: &str) {
        use windows_sys::Win32::Graphics::GdiPlus::{
            GdipCreateBitmapFromHBITMAP, GdipDisposeImage, GdipSaveImageToFile,
        };
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let png = windows_sys::core::GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
        let path: Vec<u16> = format!("{path}\0").encode_utf16().collect();
        unsafe {
            let screen = GetDC(null_mut());
            let memory = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            let previous = SelectObject(memory, bitmap);
            BitBlt(memory, 0, 0, w, h, screen, rect.left, rect.top, SRCCOPY);
            SelectObject(memory, previous);
            let mut image = null_mut();
            GdipCreateBitmapFromHBITMAP(bitmap, null_mut(), &mut image);
            GdipSaveImageToFile(image.cast(), path.as_ptr(), &png, null());
            GdipDisposeImage(image.cast());
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(null_mut(), screen);
        }
    }
}
