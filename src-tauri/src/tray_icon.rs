//! The tray mark. It is one colour with no tile behind it, so it needs a
//! colour that shows on the taskbar: white on a dark one, black on a light one.

use tauri::image::Image;
use tauri::tray::TrayIconBuilder;
#[cfg(windows)]
use tauri::AppHandle;
use tauri::Runtime;

const WHITE: &[u8] = include_bytes!("../icons/tray-white.png");
const BLACK: &[u8] = include_bytes!("../icons/tray-black.png");

/// The mark to show on a taskbar of the given shade.
fn image(light_taskbar: bool) -> Image<'static> {
    Image::from_bytes(if light_taskbar { BLACK } else { WHITE }).expect("bundled tray icon")
}

/// Give a new tray icon the right mark for this system.
pub fn apply<R: Runtime>(builder: TrayIconBuilder<R>) -> TrayIconBuilder<R> {
    // macOS tints a template image to suit the menu bar itself.
    #[cfg(target_os = "macos")]
    return builder.icon(image(true)).icon_as_template(true);
    #[cfg(not(target_os = "macos"))]
    builder.icon(image(light_taskbar()))
}

/// Match the mark to the taskbar again. The pill calls this when a Windows
/// setting changes, which covers the user switching light and dark mode.
#[cfg(windows)]
pub fn refresh<R: Runtime>(app: &AppHandle<R>) {
    if let Some(tray) = app.tray_by_id(crate::TRAY_ID) {
        let light = light_taskbar();
        log::info!(
            "tray mark for a {} taskbar",
            if light { "light" } else { "dark" }
        );
        let _ = tray.set_icon(Some(image(light)));
    }
}

/// Whether the Windows taskbar is light. It follows "Choose your default
/// Windows mode", which can differ from the app mode.
#[cfg(windows)]
fn light_taskbar() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let name: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both strings are NUL-terminated and `value` is a DWORD of `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    // Windows before 10 1903 has no value here, and its taskbar is dark.
    status == 0 && value != 0
}

/// Linux panels are mostly dark.
#[cfg(not(any(windows, target_os = "macos")))]
fn light_taskbar() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each mark is a 32 px square drawn only in its own colour.
    #[test]
    fn the_marks_are_32px_and_one_colour() {
        for (light_taskbar, ink) in [(false, 255u8), (true, 0u8)] {
            let image = image(light_taskbar);
            assert_eq!((image.width(), image.height()), (32, 32));
            let pixels: Vec<&[u8]> = image.rgba().chunks(4).collect();
            assert!(pixels.iter().any(|p| p[3] == 255), "the mark is empty");
            for p in pixels.iter().filter(|p| p[3] > 0) {
                assert_eq!(&p[..3], &[ink; 3]);
            }
        }
    }

    /// Prints what this machine's taskbar reads as. Run on Windows with
    /// `--ignored --nocapture` and compare with Settings > Colours.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn reads_the_taskbar_mode() {
        println!("light taskbar: {}", light_taskbar());
    }
}
