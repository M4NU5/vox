//! The tray popup: a small window above the tray icon, opened with a left
//! click. It shows the reading and the voice and speed you change daily.
//! Settings has the rest. Its page is `src/popup.html`, and its window is
//! declared in `tauri.conf.json`, hidden until the first click.
//!
//! It closes on Esc, when it loses focus, or on a second click of the icon.
//! The click that closes it also takes its focus away first, so the icon
//! remembers that and doesn't open it again.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Rect, WebviewWindow};

pub const LABEL: &str = "popup";

/// The window's width, in logical pixels, as in the design.
const WIDTH: f64 = 340.0;
/// Space between the popup and the taskbar or the screen edge.
const GAP: f64 = 12.0;
/// A hide this recent counts as part of the click on the icon.
const CLICK_CLOSES: Duration = Duration::from_millis(400);

/// A rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Area {
    fn right(self) -> i32 {
        self.x + self.w
    }
    fn bottom(self) -> i32 {
        self.y + self.h
    }
}

/// Where the popup's top left goes, for a tray `icon` beside the monitor's
/// `work` area (the screen minus the taskbar). It sits against the taskbar
/// on whichever edge that is, lined up with the icon, and stays inside the
/// work area. An icon inside the work area (an auto-hidden taskbar) gets the
/// popup above it, or below it near the top of the screen.
pub fn place(icon: Area, work: Area, w: i32, h: i32, gap: i32) -> (i32, i32) {
    let (cx, cy) = (icon.x + icon.w / 2, icon.y + icon.h / 2);
    let (x, y) = if icon.y >= work.bottom() {
        (cx - w / 2, work.bottom() - gap - h)
    } else if icon.bottom() <= work.y {
        (cx - w / 2, work.y + gap)
    } else if icon.right() <= work.x {
        (work.x + gap, cy - h / 2)
    } else if icon.x >= work.right() {
        (work.right() - gap - w, cy - h / 2)
    } else if icon.y - gap - h >= work.y + gap {
        (cx - w / 2, icon.y - gap - h)
    } else {
        (cx - w / 2, icon.bottom() + gap)
    };
    (
        clamp(x, work.x + gap, work.right() - gap - w),
        clamp(y, work.y + gap, work.bottom() - gap - h),
    )
}

/// `v` within `lo..=hi`, or `lo` when the popup is bigger than the space.
fn clamp(v: i32, lo: i32, hi: i32) -> i32 {
    v.min(hi).max(lo)
}

struct Popup {
    /// The icon it was opened from, for placing it again when it resizes.
    icon: Option<Rect>,
    /// The page's height, in logical pixels, as it last reported it.
    height: f64,
    hidden_at: Option<Instant>,
    /// The click on the icon now in progress closes the popup.
    click_closes: bool,
}

static POPUP: Mutex<Popup> = Mutex::new(Popup {
    icon: None,
    height: 360.0,
    hidden_at: None,
    click_closes: false,
});

fn state() -> std::sync::MutexGuard<'static, Popup> {
    POPUP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Make the popup's window, hidden. Its config has `create: false`: Tauri
/// makes the windows it creates before the app's setup, and a page loaded
/// then can ask for the settings before they are there. It also has
/// `focus: false`, or the hidden window takes focus from Settings at launch.
pub fn create(app: &AppHandle) -> tauri::Result<()> {
    if let Some(config) = app.config().app.windows.iter().find(|w| w.label == LABEL) {
        tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
    }
    Ok(())
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

fn is_open(app: &AppHandle) -> bool {
    window(app).is_some_and(|w| w.is_visible().unwrap_or(false))
}

/// The mouse went down on the tray icon. If the popup is open, or was open
/// a moment ago (the press took its focus), this click closes it.
pub fn icon_pressed(app: &AppHandle) {
    let open = is_open(app);
    let just_hidden = state()
        .hidden_at
        .is_some_and(|t| t.elapsed() < CLICK_CLOSES);
    state().click_closes = open || just_hidden;
    if open {
        hide(app);
    }
}

/// The mouse came up on the tray icon: open the popup, unless the press closed it.
pub fn icon_released(app: &AppHandle, icon: Rect) {
    if std::mem::take(&mut state().click_closes) {
        return;
    }
    state().icon = Some(icon);
    let Some(w) = window(app) else {
        return;
    };
    fit(app);
    let _ = w.show();
    let _ = w.set_focus();
}

/// Hide the popup. Returns whether it was open. If it had focus (Esc, or
/// the read key), the app you were in gets it back: left to itself, Windows
/// can give it to nothing, as it was opened from the taskbar.
pub fn hide(app: &AppHandle) -> bool {
    let Some(w) = window(app) else {
        return false;
    };
    let open = w.is_visible().unwrap_or(false);
    if open {
        let focused = w.is_focused().unwrap_or(false);
        state().hidden_at = Some(Instant::now());
        let _ = w.hide();
        #[cfg(windows)]
        if focused {
            if let Ok(popup) = w.hwnd() {
                focus_previous_app(popup.0);
            }
        }
        #[cfg(not(windows))]
        let _ = focused;
    }
    open
}

/// Give focus to the top window in the stacking order, other than the
/// `popup`, that could have had it: the window you were in before the popup.
/// Always-on-top windows come first in that order, so they are passed over
/// unless nothing else qualifies. The cost: if you were in a pinned
/// always-on-top window, focus goes to the window under it instead. Vox
/// still has the right to set the foreground, since the popup had it.
#[cfg(windows)]
fn focus_previous_app(popup: *mut core::ffi::c_void) {
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetLastActivePopup, GetTopWindow, GetWindow, GetWindowLongW, IsIconic,
        IsWindowVisible, SetForegroundWindow, GWL_EXSTYLE, GW_HWNDNEXT, GW_OWNER, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };
    // The taskbar, its tray overflow and the desktop.
    const SHELL: [&str; 6] = [
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "Progman",
        "WorkerW",
    ];
    // SAFETY: plain Win32 queries on window handles; a handle that has gone
    // away makes them return zero or fail, which skips it.
    unsafe {
        for allow_topmost in [false, true] {
            let mut h = GetTopWindow(std::ptr::null_mut());
            while !h.is_null() {
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                let mut cloaked: u32 = 0;
                DwmGetWindowAttribute(
                    h,
                    DWMWA_CLOAKED as u32,
                    (&mut cloaked as *mut u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                let mut class = [0u16; 64];
                let len = GetClassNameW(h, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
                let class = String::from_utf16_lossy(&class[..len]);
                if h != popup
                    && IsWindowVisible(h) != 0
                    && IsIconic(h) == 0
                    && GetWindow(h, GW_OWNER).is_null()
                    && ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) == 0
                    // Click-through overlays.
                    && ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)
                        != WS_EX_LAYERED | WS_EX_TRANSPARENT
                    && (allow_topmost || ex & WS_EX_TOPMOST == 0)
                    && cloaked == 0
                    && !SHELL.contains(&class.as_str())
                {
                    // As Alt+Tab does: a dialog it has open, if any, else the window.
                    let dialog = GetLastActivePopup(h);
                    SetForegroundWindow(if IsWindowVisible(dialog) != 0 {
                        dialog
                    } else {
                        h
                    });
                    return;
                }
                h = GetWindow(h, GW_HWNDNEXT);
            }
        }
    }
}

/// Hide the popup before a capture, and wait for its focus to go back to
/// the app the selection is in, so the copy shortcut reaches that app.
pub fn hide_for_capture(app: &AppHandle) {
    if !hide(app) {
        return;
    }
    let Some(w) = window(app) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(300);
    while w.is_focused().unwrap_or(false) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The page's content is `height` logical pixels tall.
pub fn set_height(app: &AppHandle, height: f64) {
    state().height = height.clamp(80.0, 800.0);
    if is_open(app) {
        fit(app);
    }
}

/// Size the window to the page and place it by the icon it was opened from.
fn fit(app: &AppHandle) {
    let (icon, height) = {
        let s = state();
        (s.icon, s.height)
    };
    let (Some(w), Some(icon)) = (window(app), icon) else {
        return;
    };
    let Some((pos, size)) = layout(app, icon, height) else {
        let _ = w.set_size(LogicalSize::new(WIDTH, height));
        return;
    };
    // Moving to a monitor with another scale can resize the window, so
    // move it first, then size it, then put its edge in place again.
    let _ = w.set_position(pos);
    let _ = w.set_size(size);
    let _ = w.set_position(pos);
}

/// Where the popup goes for `icon` and how big it is, in physical pixels,
/// for a page `height` logical pixels tall.
fn layout(
    app: &AppHandle,
    icon: Rect,
    height: f64,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
    // The tray reports physical pixels on Windows; the scale only matters elsewhere.
    let probe = icon.position.to_physical::<f64>(1.0);
    let monitor = app
        .monitor_from_point(probe.x, probe.y)
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten())?;
    let scale = monitor.scale_factor();
    let pos = icon.position.to_physical::<i32>(scale);
    let isize = icon.size.to_physical::<i32>(scale);
    let work = monitor.work_area();
    let work = Area {
        x: work.position.x,
        y: work.position.y,
        w: work.size.width as i32,
        h: work.size.height as i32,
    };
    let gap = (GAP * scale).round() as i32;
    let w = (WIDTH * scale).round() as i32;
    let h = fit_height((height * scale).round() as i32, work, gap);
    let icon = Area {
        x: pos.x,
        y: pos.y,
        w: isize.width,
        h: isize.height,
    };
    let (x, y) = place(icon, work, w, h, gap);
    Some((
        PhysicalPosition::new(x, y),
        PhysicalSize::new(w as u32, h as u32),
    ))
}

/// The window's height for a page `content` tall: all of it, unless that is
/// taller than the work area allows. The page then scrolls.
pub fn fit_height(content: i32, work: Area, gap: i32) -> i32 {
    content.min(work.h - 2 * gap).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: i32 = 340;
    const H: i32 = 400;
    const GAP: i32 = 12;
    /// A 1920 × 1080 screen.
    const SCREEN: Area = Area {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };

    fn icon(x: i32, y: i32) -> Area {
        Area { x, y, w: 24, h: 24 }
    }

    #[test]
    fn bottom_taskbar_puts_it_above_the_icon() {
        let work = Area { h: 1032, ..SCREEN };
        let (x, y) = place(icon(1700, 1044), work, W, H, GAP);
        assert_eq!((x, y), (1712 - W / 2, 1032 - GAP - H));
    }

    #[test]
    fn an_icon_near_the_corner_keeps_it_on_screen() {
        let work = Area { h: 1032, ..SCREEN };
        let (x, _) = place(icon(1890, 1044), work, W, H, GAP);
        assert_eq!(x, 1920 - GAP - W);
    }

    #[test]
    fn top_taskbar_puts_it_below() {
        let work = Area {
            y: 48,
            h: 1032,
            ..SCREEN
        };
        let (x, y) = place(icon(1700, 12), work, W, H, GAP);
        assert_eq!((x, y), (1712 - W / 2, 48 + GAP));
    }

    #[test]
    fn left_taskbar_puts_it_beside_the_icon() {
        let work = Area {
            x: 60,
            w: 1860,
            ..SCREEN
        };
        let (x, y) = place(icon(18, 900), work, W, H, GAP);
        assert_eq!(x, 60 + GAP);
        // Centred on the icon would run past the bottom, so it is clamped.
        assert_eq!(y, 1080 - GAP - H);
        let (_, y) = place(icon(18, 500), work, W, H, GAP);
        assert_eq!(y, 512 - H / 2);
    }

    #[test]
    fn right_taskbar_puts_it_beside_the_icon() {
        let work = Area { w: 1860, ..SCREEN };
        let (x, y) = place(icon(1878, 40), work, W, H, GAP);
        assert_eq!(x, 1860 - GAP - W);
        assert_eq!(y, GAP);
    }

    #[test]
    fn auto_hidden_taskbar_puts_it_above_or_below_the_icon() {
        let (x, y) = place(icon(1700, 1050), SCREEN, W, H, GAP);
        assert_eq!((x, y), (1712 - W / 2, 1050 - GAP - H));
        let (_, y) = place(icon(1700, 6), SCREEN, W, H, GAP);
        assert_eq!(y, 30 + GAP);
    }

    #[test]
    fn a_second_monitor_uses_its_own_work_area() {
        // A monitor left of the primary, with negative coordinates.
        let work = Area {
            x: -2560,
            y: 0,
            w: 2560,
            h: 1392,
        };
        let (x, y) = place(icon(-300, 1404), work, W, H, GAP);
        assert_eq!((x, y), (-288 - W / 2, 1392 - GAP - H));
    }

    #[test]
    fn a_page_taller_than_the_screen_is_cut_to_fit_and_scrolls() {
        // 1366 × 768 at 200%: 683 physical pixels of work area under a 40 px taskbar.
        let work = Area {
            x: 0,
            y: 0,
            w: 1366,
            h: 728,
        };
        let h = fit_height(912, work, 24);
        assert_eq!(h, 728 - 48);
        let (_, y) = place(icon(1300, 738), work, 680, h, 24);
        assert_eq!((y, y + h), (24, 728 - 24));
        assert_eq!(fit_height(400, work, 24), 400);
    }

    #[test]
    fn it_always_lands_inside_the_work_area() {
        let works = [
            Area { h: 1032, ..SCREEN },
            Area {
                y: 48,
                h: 1032,
                ..SCREEN
            },
            Area {
                x: 60,
                w: 1860,
                ..SCREEN
            },
            Area { w: 1860, ..SCREEN },
            SCREEN,
        ];
        for work in works {
            for ix in (-30..1950).step_by(97) {
                for iy in (-30..1110).step_by(53) {
                    let (x, y) = place(icon(ix, iy), work, W, H, GAP);
                    assert!(
                        x >= work.x + GAP && x + W <= work.right() - GAP,
                        "{work:?} {ix},{iy}"
                    );
                    assert!(
                        y >= work.y + GAP && y + H <= work.bottom() - GAP,
                        "{work:?} {ix},{iy}"
                    );
                }
            }
        }
    }
}
