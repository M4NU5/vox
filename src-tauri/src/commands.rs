//! Tauri commands invoked from the settings window and the tray popup.

use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State, Window};
use tauri_plugin_autostart::ManagerExt;

use crate::download;
use crate::reader::{self, AppState};
use crate::settings::{self, Provider, Settings};
use crate::tts::{self, SAMPLE_TEXT};
use crate::voice::Voice;

#[derive(Serialize)]
pub struct ProviderStatus {
    pub has_openai: bool,
    pub has_elevenlabs: bool,
}

#[tauri::command]
pub fn get_settings(state: State<AppState>) -> Settings {
    state.settings.lock().map(|g| g.clone()).unwrap_or_default()
}

#[tauri::command]
pub fn get_provider_status() -> ProviderStatus {
    ProviderStatus {
        has_openai: Provider::Openai.has_key(),
        has_elevenlabs: Provider::Elevenlabs.has_key(),
    }
}

#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    window: Window,
    state: State<AppState>,
    new: Settings,
) -> Result<(), String> {
    store(&app, &state, window.label(), new)
}

/// Change only the named settings. The popup uses this, so it never writes
/// back a stale copy of the ones it doesn't show.
#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    window: Window,
    state: State<AppState>,
    changes: Map<String, Value>,
) -> Result<(), String> {
    // Never merge onto defaults: that would save them over everything else.
    let current = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let new = merge(&current, changes)?;
    store(&app, &state, window.label(), new)
}

/// `current` with `changes` applied. A name Settings doesn't have is an error.
fn merge(current: &Settings, changes: Map<String, Value>) -> Result<Settings, String> {
    let mut value = serde_json::to_value(current).map_err(|e| e.to_string())?;
    let fields = value.as_object_mut().ok_or("settings are not an object")?;
    for (name, v) in changes {
        if !fields.contains_key(&name) {
            return Err(format!("no setting called {name}"));
        }
        fields.insert(name, v);
    }
    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// Sent to every window after settings are saved, so the popup and the
/// settings window show the same thing. `from` is the window that saved.
#[derive(Clone, Serialize)]
struct SettingsChanged<'a> {
    settings: &'a Settings,
    from: &'a str,
}

fn store(app: &AppHandle, state: &AppState, from: &str, new: Settings) -> Result<(), String> {
    let new = Settings {
        speed: settings::snap_speed(new.speed),
        ..new
    };
    // Persist to disk.
    settings::save(&new)?;

    // Apply autostart preference.
    let autostart = app.autolaunch();
    if new.launch_at_startup {
        let _ = autostart.enable();
    } else {
        let _ = autostart.disable();
    }

    // Update in-memory copy.
    let old_speed = state.settings.lock().ok().map(|mut g| {
        let old = g.speed;
        *g = new.clone();
        old
    });
    if let Some(old) = old_speed {
        crate::reader::speed_changed(app, old, new.speed);
    }
    // They are saved now, even if a shortcut below fails.
    let _ = app.emit(
        "settings-changed",
        SettingsChanged {
            settings: &new,
            from,
        },
    );

    // Re-register global shortcuts with any new key combos.
    crate::register_hotkeys(app, &new)?;
    // Turning the pill on mid-reading shows it now.
    crate::pill::refresh();

    Ok(())
}

#[tauri::command]
pub fn set_api_key(provider: Provider, key: String) -> Result<(), String> {
    settings::set_api_key(provider, &key)
}

#[tauri::command]
pub fn has_api_key(provider: Provider) -> Result<bool, String> {
    Ok(provider.has_key())
}

/// On a blocking thread, so the PowerShell it may start holds up neither
/// the main thread nor the async runtime.
#[tauri::command]
pub async fn list_local_voices() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(tts::local::list_voices)
        .await
        .unwrap_or_default()
}

#[derive(Serialize)]
pub struct PiperVoiceInfo {
    pub key: String,
    pub name: String,
    pub installed: bool,
}

#[tauri::command]
pub fn list_piper_voices() -> Vec<PiperVoiceInfo> {
    download::PIPER_VOICES
        .iter()
        .map(|v| PiperVoiceInfo {
            key: v.key.to_string(),
            name: v.name.to_string(),
            installed: download::voice_installed(v.key),
        })
        .collect()
}

#[derive(Serialize)]
pub struct PiperStatus {
    pub engine: bool,
    pub voice: bool,
}

/// The output devices connected now, for the Output picker. Bounded: a
/// stuck audio driver mustn't leave the window waiting.
#[tauri::command]
pub async fn list_output_devices() -> Result<crate::player::OutputDevices, String> {
    static SCAN: Slot = Mutex::new(None);
    tauri::async_runtime::spawn_blocking(|| {
        join_scan(
            &SCAN,
            crate::player::list_output_devices,
            Duration::from_secs(3),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

type Listing = Result<crate::player::OutputDevices, String>;
type Slot = Mutex<Option<Arc<Scan>>>;

/// One device scan, and its answer once it has one.
#[derive(Default)]
struct Scan {
    answer: Mutex<Option<Listing>>,
    done: Condvar,
}

/// Waits up to `timeout` for the scan in `slot`, starting one if none is
/// running. Callers that arrive while one runs share its answer, so both
/// windows opening at once each get the list, and a driver that hangs holds
/// one thread, not one per refresh.
fn join_scan(slot: &'static Slot, run: fn() -> Listing, timeout: Duration) -> Listing {
    let scan = {
        let mut current = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(scan) = current.as_ref() {
            scan.clone()
        } else {
            let scan = Arc::new(Scan::default());
            *current = Some(scan.clone());
            let worker = scan.clone();
            std::thread::spawn(move || {
                /// Frees the slot, then answers, when the worker ends (in
                /// debug builds even by panicking; release aborts). Freed
                /// first, so a call made after the answer starts a fresh scan.
                struct Finish(&'static Slot, Arc<Scan>, Option<Listing>);
                impl Drop for Finish {
                    fn drop(&mut self) {
                        let answer = self
                            .2
                            .take()
                            .unwrap_or(Err("listing audio devices failed".into()));
                        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        *self.1.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer);
                        self.1.done.notify_all();
                    }
                }
                let mut finish = Finish(slot, worker, None);
                finish.2 = Some(run());
            });
            scan
        }
    };
    let answer = scan.answer.lock().unwrap_or_else(|e| e.into_inner());
    let (answer, _) = scan
        .done
        .wait_timeout_while(answer, timeout, |a| a.is_none())
        .unwrap_or_else(|e| e.into_inner());
    answer
        .clone()
        .unwrap_or_else(|| Err("listing audio devices timed out".into()))
}

#[tauri::command]
pub fn piper_status(voice: String) -> PiperStatus {
    let setup = Voice::new(Provider::Piper, &voice).setup();
    PiperStatus {
        engine: setup.engine,
        voice: setup.data,
    }
}

/// Download the Piper engine and the given voice (if missing). Runs on a worker
/// thread and reports progress via `hd-progress`; finishes with `hd-done`.
#[tauri::command]
pub fn ensure_piper(app: AppHandle, voice: String) {
    std::thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            download::ensure_engine(&app)?;
            download::ensure_voice(&app, &voice)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                let _ = app.emit("hd-done", serde_json::json!({ "ok": true }));
            }
            Err(e) => {
                let _ = app.emit("hd-done", serde_json::json!({ "ok": false, "error": e }));
            }
        }
    });
}

#[derive(Serialize)]
pub struct KokoroStatus {
    pub engine: bool,
    pub model: bool,
}

#[tauri::command]
pub fn kokoro_status(state: State<AppState>) -> KokoroStatus {
    let voice = get_settings(state).kokoro_voice;
    let setup = Voice::new(Provider::Kokoro, &voice).setup();
    KokoroStatus {
        engine: setup.engine,
        model: setup.data,
    }
}

/// Download the Kokoro model (if missing). Runs on a worker thread and
/// reports progress via `kokoro-progress`; finishes with `kokoro-done`.
#[tauri::command]
pub fn ensure_kokoro(app: AppHandle) {
    std::thread::spawn(move || {
        if download::kokoro_model_installed() {
            let _ = app.emit("kokoro-done", serde_json::json!({ "ok": true }));
        } else {
            // Emits kokoro-done itself, also when a reading started it.
            let _ = download::ensure_kokoro_model(&app);
        }
    });
}

#[tauri::command]
pub fn read_now(app: AppHandle) {
    reader::read_selection(&app);
}

#[tauri::command]
pub fn stop_playback(app: AppHandle) {
    reader::trigger_stop(&app);
}

/// Speak a fixed sample using the provided (possibly unsaved) settings.
#[tauri::command]
pub fn test_voice(app: AppHandle, settings: Settings) -> Result<(), String> {
    // Run off the UI thread; starting an engine can take a moment.
    let trace = crate::latency::start(std::time::Instant::now());
    std::thread::spawn(move || {
        reader::speak_text(&app, &settings, SAMPLE_TEXT, trace);
    });
    Ok(())
}

/// What the popup shows of the reading: its stage, and how far it has got.
#[derive(Serialize)]
pub struct ReadingState {
    /// idle, starting, playing, paused or catching_up.
    pub stage: &'static str,
    pub position_ms: u64,
    /// Read by the System voice, which the popup offers only Stop for.
    pub system: bool,
    /// A change of speed reaches this reading from its next chunk.
    pub live_speed: bool,
}

/// Cheap enough to poll while the popup is open.
#[tauri::command]
pub fn reading_state(state: State<AppState>) -> ReadingState {
    use crate::pill::Stage;
    let peek = state.narrator.peek();
    let stage = match peek {
        Some(p) => Stage::of(p.state, p.buffered),
        // Opening the engine: a cold model load, or a first download.
        None if state.narrator.is_opening() => Stage::Starting,
        None => Stage::Hidden,
    };
    let provider = *state
        .reading_provider
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ReadingState {
        stage: match stage {
            Stage::Starting => "starting",
            Stage::Playing => "playing",
            Stage::Paused => "paused",
            Stage::CatchingUp => "catching_up",
            Stage::Hidden | Stage::Failed => "idle",
        },
        position_ms: peek.map_or(0, |p| p.position.as_millis() as u64),
        system: provider == Provider::Local,
        live_speed: provider.live_speed(),
    }
}

#[tauri::command]
pub fn pause_reading(app: AppHandle) {
    reader::toggle_pause(&app);
}

#[tauri::command]
pub fn skip_reading(app: AppHandle, forward: bool) {
    reader::skip(&app, forward);
}

#[tauri::command]
pub fn open_settings(app: AppHandle) {
    crate::show_main(&app);
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

/// Esc in the popup.
#[tauri::command]
pub fn hide_popup(app: AppHandle) {
    crate::popup::hide(&app);
}

/// The popup's page is `height` logical pixels tall.
#[tauri::command]
pub fn fit_popup(app: AppHandle, height: f64) {
    crate::popup::set_height(&app, height);
}

#[cfg(test)]
mod tests {
    use super::{join_scan, Listing, Slot};
    use crate::player::OutputDevices;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn callers_during_a_scan_share_its_answer() {
        static SLOT: Slot = Mutex::new(None);
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        fn slow() -> Listing {
            RUNS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok(OutputDevices {
                default: None,
                devices: vec!["Headset".into()],
            })
        }
        let a = std::thread::spawn(|| join_scan(&SLOT, slow, Duration::from_secs(2)));
        let b = std::thread::spawn(|| join_scan(&SLOT, slow, Duration::from_secs(2)));
        for t in [a, b] {
            assert_eq!(t.join().unwrap().unwrap().devices, ["Headset"]);
        }
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);
        // The scan has ended, so the next call makes a fresh one.
        join_scan(&SLOT, slow, Duration::from_secs(2)).unwrap();
        assert_eq!(RUNS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_stuck_scan_times_out_without_blocking_the_caller() {
        static SLOT: Slot = Mutex::new(None);
        fn stuck() -> Listing {
            std::thread::sleep(Duration::from_millis(500));
            Ok(OutputDevices::default())
        }
        let err = join_scan(&SLOT, stuck, Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("timed out"));
    }

    use super::*;
    use serde_json::json;

    fn changes(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn merge_changes_only_the_named_settings() {
        let current = Settings {
            provider: Provider::Kokoro,
            speed: 1.6,
            ..Settings::default()
        };
        let new = merge(&current, changes(json!({ "kokoro_voice": "bf_emma" }))).unwrap();
        assert_eq!(new.kokoro_voice, "bf_emma");
        assert_eq!(new.provider, Provider::Kokoro);
        assert_eq!(new.speed, 1.6);
        assert_eq!(new.read_hotkey, current.read_hotkey);
    }

    #[test]
    fn merge_refuses_unknown_or_wrongly_typed_settings() {
        let current = Settings::default();
        assert!(merge(&current, changes(json!({ "volume": 3 }))).is_err());
        assert!(merge(&current, changes(json!({ "speed": "fast" }))).is_err());
    }
}
