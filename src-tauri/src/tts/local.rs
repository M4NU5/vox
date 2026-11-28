//! Local system voice: no API key, works offline. Each chunk is rendered to
//! a WAV file by the platform's built-in speech tool, so the system voice
//! plays through the same reading as every other provider (pause, skip, the
//! pill). Shelling out avoids COM/threading pitfalls.
//!
//! * Windows: PowerShell + `System.Speech.Synthesis`
//! * macOS:   `say`
//! * Linux:   `espeak-ng` (or `espeak`)

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::settings::Settings;
use crate::timeline::Pcm;

/// Silence kept before the first sound and after the last. The lead keeps
/// soft first sounds like "f" and "h". The speech tools
/// pad each file (SAPI: about 0.3 s before and 0.8 s after), which would put
/// a second of dead air at every chunk boundary.
const LEAD: Duration = Duration::from_millis(100);
const TAIL: Duration = Duration::from_millis(200);
/// Quieter than this counts as silence: about -40 dBFS.
const SILENT: i16 = 328;

/// The system voice, opened for one reading.
pub struct Engine {
    voice: String,
    rate: i32,
    /// Holds each chunk's text and WAV while it renders.
    dir: PathBuf,
    next: u64,
    /// The speech tool rendering a chunk now, so Stop can kill it.
    child: Arc<Mutex<Option<Child>>>,
    killed: Arc<AtomicBool>,
    #[cfg(all(unix, not(target_os = "macos")))]
    exe: &'static str,
}

impl Engine {
    pub fn open(settings: &Settings) -> Result<Engine, String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        let exe = espeak()?;
        static OPENED: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vox-system-voice-{}-{}-{}",
            std::process::id(),
            OPENED.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        private_dir(&dir).map_err(|e| format!("system voice temp dir: {e}"))?;
        Ok(Engine {
            voice: settings.local_voice.trim().to_string(),
            rate: settings.local_rate,
            dir,
            next: 0,
            child: Arc::default(),
            killed: Arc::default(),
            #[cfg(all(unix, not(target_os = "macos")))]
            exe,
        })
    }

    /// Kills the chunk rendering now, and any later one, from another thread.
    pub fn killer(&self) -> impl FnOnce() + Send + 'static {
        let (child, killed) = (self.child.clone(), self.killed.clone());
        move || {
            killed.store(true, Ordering::SeqCst);
            if let Some(c) = child.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                let _ = c.kill();
            }
        }
    }

    pub fn synthesize(&mut self, text: &str) -> Result<Pcm, String> {
        let txt = self.dir.join(format!("{}.txt", self.next));
        let wav = self.dir.join(format!("{}.wav", self.next));
        self.next += 1;
        std::fs::write(&txt, text.as_bytes()).map_err(|e| format!("system voice text: {e}"))?;
        let result = self.render(self.command(&txt, &wav));
        let _ = std::fs::remove_file(&txt);
        let bytes = std::fs::read(&wav);
        let _ = std::fs::remove_file(&wav);
        result?;
        let bytes = match bytes {
            Ok(bytes) => bytes,
            // espeak writes nothing for a chunk with nothing to say, like "---".
            #[cfg(all(unix, not(target_os = "macos")))]
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Never played, so the rate doesn't matter.
                return Ok(Pcm {
                    samples: Vec::new(),
                    sample_rate: 22_050,
                    channels: 1,
                });
            }
            Err(e) => return Err(format!("read system voice audio: {e}")),
        };
        let pcm = Pcm::decode(bytes)?;
        Ok(trim_silence(pcm))
    }

    /// Run `cmd` to the end, or until killed.
    fn render(&self, mut cmd: Command) -> Result<(), String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start the system voice: {e}"))?;
        let stderr = child.stderr.take();
        *self.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        // A stop that came before the child was stored still kills it.
        if self.killed.load(Ordering::SeqCst) {
            (self.killer())();
        }
        // Ends when the tool exits or is killed.
        // Windows PowerShell writes the OEM code page, so not always UTF-8.
        let mut err = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut err);
        }
        let err = String::from_utf8_lossy(&err);
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        let status = child
            .map(|mut c| c.wait())
            .transpose()
            .map_err(|e| format!("the system voice: {e}"))?;
        match status {
            Some(s) if s.success() => Ok(()),
            _ if self.killed.load(Ordering::SeqCst) => Err("stopped".into()),
            status => {
                let last = err.lines().rev().find(|l| !l.trim().is_empty());
                Err(match (last, status) {
                    (Some(line), _) => format!("the system voice failed: {}", line.trim()),
                    (None, Some(s)) => format!("the system voice failed ({s})"),
                    (None, None) => "the system voice failed".into(),
                })
            }
        }
    }

    #[cfg(windows)]
    fn command(&self, txt: &Path, wav: &Path) -> Command {
        let mut cmd = sapi_command("powershell", &self.voice, self.rate, txt, wav);
        super::hide_console(&mut cmd);
        cmd
    }

    #[cfg(target_os = "macos")]
    fn command(&self, txt: &Path, wav: &Path) -> Command {
        let mut cmd = Command::new("say");
        if !self.voice.is_empty() {
            cmd.args(["-v", &self.voice]);
        }
        if self.rate != 0 {
            let wpm = (180 + self.rate * 12).clamp(80, 400);
            cmd.args(["-r", &wpm.to_string()]);
        }
        cmd.args(["--file-format=WAVE", "--data-format=LEI16@22050", "-o"])
            .arg(wav)
            .arg("-f")
            .arg(txt);
        cmd
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn command(&self, txt: &Path, wav: &Path) -> Command {
        let mut cmd = Command::new(self.exe);
        if !self.voice.is_empty() {
            cmd.args(["-v", &self.voice]);
        }
        if self.rate != 0 {
            let wpm = (175 + self.rate * 15).clamp(80, 450);
            cmd.args(["-s", &wpm.to_string()]);
        }
        cmd.arg("-w").arg(wav).arg("-f").arg(txt);
        cmd
    }
}

/// Cut `pcm` to its sound, keeping [`LEAD`] before and [`TAIL`] after.
/// All-silent audio is left alone.
fn trim_silence(pcm: Pcm) -> Pcm {
    let channels = usize::from(pcm.channels.max(1));
    let loud = |s: &i16| s.unsigned_abs() > SILENT.unsigned_abs();
    let (Some(first), Some(last)) = (
        pcm.samples.iter().position(loud),
        pcm.samples.iter().rposition(loud),
    ) else {
        return pcm;
    };
    let frames = |d: Duration| (d.as_secs_f64() * f64::from(pcm.sample_rate)) as usize;
    let start = (first / channels).saturating_sub(frames(LEAD)) * channels;
    let end = ((last / channels + 1 + frames(TAIL)) * channels).min(pcm.samples.len());
    Pcm {
        samples: pcm.samples[start..end].to_vec(),
        ..pcm
    }
}

/// Create `dir` readable only by this user: it holds the text being read.
/// (Windows' %TEMP% is already per-user.)
fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Renders `$env:VOX_TXT` to a 22.05 kHz 16-bit mono `$env:VOX_WAV`. Values
/// come in through the environment, never spliced into the script, so no
/// voice name or path can be read as code. Errors print just their message:
/// PowerShell's own report ends with a FullyQualifiedErrorId line.
#[cfg(any(windows, test))]
const SAPI_SCRIPT: &str = "$ErrorActionPreference = 'Stop'; try { \
    Add-Type -AssemblyName System.Speech; \
    $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
    $s.Rate = [int]$env:VOX_RATE; \
    if ($env:VOX_VOICE) { try { $s.SelectVoice($env:VOX_VOICE) } catch {} }; \
    $f = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(22050, \
      [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, \
      [System.Speech.AudioFormat.AudioChannel]::Mono); \
    $s.SetOutputToWaveFile($env:VOX_WAV, $f); \
    $s.Speak([IO.File]::ReadAllText($env:VOX_TXT, [Text.Encoding]::UTF8)); \
    $s.Dispose() } catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }";

#[cfg(any(windows, test))]
fn sapi_command(powershell: &str, voice: &str, rate: i32, txt: &Path, wav: &Path) -> Command {
    let mut cmd = Command::new(powershell);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SAPI_SCRIPT])
        .env("VOX_VOICE", voice)
        .env("VOX_RATE", rate.clamp(-10, 10).to_string())
        .env("VOX_TXT", txt)
        .env("VOX_WAV", wav);
    cmd
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The installed espeak, preferring espeak-ng.
#[cfg(all(unix, not(target_os = "macos")))]
fn espeak() -> Result<&'static str, String> {
    ["espeak-ng", "espeak"]
        .into_iter()
        .find(|exe| Command::new(exe).arg("--version").output().is_ok())
        .ok_or_else(|| {
            "No local speech engine found. Install `espeak-ng` (e.g. `sudo apt install espeak-ng`)."
                .to_string()
        })
}

/// List available local voice names (best effort; empty on failure).
pub fn list_voices() -> Vec<String> {
    #[cfg(windows)]
    {
        list_windows()
    }
    #[cfg(target_os = "macos")]
    {
        list_macos()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        list_linux()
    }
}

// --- Windows -----------------------------------------------------------------

#[cfg(windows)]
fn list_windows() -> Vec<String> {
    let script = "Add-Type -AssemblyName System.Speech; \
        (New-Object System.Speech.Synthesis.SpeechSynthesizer).GetInstalledVoices() \
        | ForEach-Object { $_.VoiceInfo.Name }";
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    super::hide_console(&mut cmd);
    let out = cmd.output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

// --- macOS -------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn list_macos() -> Vec<String> {
    let out = Command::new("say").args(["-v", "?"]).output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| {
                // Format: "Alex                en_US    # comment"
                let name = line.split("  ").next()?.trim();
                if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

// --- Linux -------------------------------------------------------------------

#[cfg(all(unix, not(target_os = "macos")))]
fn list_linux() -> Vec<String> {
    for exe in ["espeak-ng", "espeak"] {
        if let Ok(o) = Command::new(exe).arg("--voices").output() {
            let voices: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .skip(1) // header row
                .filter_map(|line| line.split_whitespace().nth(3).map(|s| s.to_string()))
                .collect();
            if !voices.is_empty() {
                return voices;
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_temp_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("vox-private-test-{}", std::process::id()));
        private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(mode, 0o700);
    }

    /// An engine with its own empty folder. Never a shared folder such as
    /// the temp dir itself: dropping the engine deletes its folder.
    #[cfg(unix)]
    fn engine() -> Engine {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vox-system-voice-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        private_dir(&dir).unwrap();
        Engine {
            voice: String::new(),
            rate: 0,
            dir,
            next: 0,
            child: Arc::default(),
            killed: Arc::default(),
            #[cfg(not(target_os = "macos"))]
            exe: "espeak-ng",
        }
    }

    #[cfg(unix)]
    fn sleep() -> Command {
        let mut cmd = Command::new("sleep");
        cmd.arg("10");
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_a_chunk_mid_render() {
        let engine = engine();
        let kill = engine.killer();
        let started = std::time::Instant::now();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            kill();
        });
        assert_eq!(engine.render(sleep()), Err("stopped".into()));
        assert!(started.elapsed() < Duration::from_secs(5));
        killer.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_before_the_render_starts_still_kills_it() {
        let engine = engine();
        (engine.killer())();
        let started = std::time::Instant::now();
        assert_eq!(engine.render(sleep()), Err("stopped".into()));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_render_reports_its_last_error_line() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf 'first\\nZugriff verweigert \\377\\n' >&2; exit 1",
        ]);
        let err = engine().render(cmd).unwrap_err();
        assert!(
            err.starts_with("the system voice failed: Zugriff verweigert"),
            "{err}"
        );
    }

    fn pcm(samples: Vec<i16>) -> Pcm {
        Pcm {
            samples,
            sample_rate: 1000,
            channels: 1,
        }
    }

    #[test]
    fn padding_is_trimmed_to_a_short_lead_and_tail() {
        let mut samples = vec![0; 300];
        samples.extend([5000; 100]);
        samples.extend(vec![10; 800]);
        let out = trim_silence(pcm(samples));
        // 100 ms lead + 100 ms sound + 200 ms tail at 1 kHz.
        assert_eq!(out.samples.len(), 400);
        assert_eq!(out.samples[100], 5000);
        assert_eq!(out.samples[99], 0);
    }

    #[test]
    fn short_padding_and_silence_are_left_alone() {
        assert_eq!(trim_silence(pcm(vec![5000; 10])).samples.len(), 10);
        assert_eq!(trim_silence(pcm(vec![0; 10])).samples.len(), 10);
    }

    #[test]
    fn stereo_is_cut_on_frame_boundaries() {
        let mut samples = vec![0; 400];
        samples.extend([5000, 5000]);
        let out = trim_silence(Pcm {
            samples,
            sample_rate: 1000,
            channels: 2,
        });
        assert_eq!(out.samples.len() % 2, 0);
        assert_eq!(out.samples.len(), 2 * 101);
    }

    /// Renders with the real Windows voice through the command the engine
    /// runs, from a folder whose name has a curly quote, with a voice name
    /// that tries to run code, then decodes it as a reading would.
    #[test]
    #[ignore = "needs WSL with Windows PowerShell"]
    fn windows_voice_renders_a_chunk_that_decodes() {
        let win = |p: &Path| {
            let out = Command::new("wslpath").arg("-w").arg(p).output().unwrap();
            PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
        };
        let temp = Command::new("cmd.exe")
            .args(["/c", "echo %TEMP%"])
            .output()
            .unwrap();
        let temp = String::from_utf8(temp.stdout).unwrap();
        let temp = Command::new("wslpath").arg(temp.trim()).output().unwrap();
        let dir = PathBuf::from(String::from_utf8(temp.stdout).unwrap().trim())
            .join(format!("vox-o\u{2019}brien-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (txt, wav) = (dir.join("0.txt"), dir.join("0.wav"));
        std::fs::write(&txt, "This is a test of Vox. Naïve café text.").unwrap();
        let run = |voice: &str, wav: &Path| {
            let mut cmd = sapi_command("powershell.exe", voice, 0, &win(&txt), &win(wav));
            cmd.env("WSLENV", "VOX_VOICE:VOX_RATE:VOX_TXT:VOX_WAV");
            cmd.output().unwrap()
        };

        let sneaky = "x\u{2019}+[string][Console]::Out.WriteLine(1234567)+\u{2019}";
        let out = run(sneaky, &wav);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("1234567"));
        let raw = Pcm::decode(std::fs::read(&wav).unwrap()).unwrap();
        assert_eq!((raw.sample_rate, raw.channels), (22_050, 1));
        let pcm = trim_silence(raw.clone());
        println!(
            "rendered {:.2} s, {:.2} s after trimming",
            raw.duration().as_secs_f32(),
            pcm.duration().as_secs_f32()
        );
        assert!(pcm.duration().as_secs_f32() > 1.0);
        assert!(pcm.duration() < raw.duration());
        assert!(pcm.samples.iter().any(|&s| s.abs() > 1000), "audible");

        // A failure reports its message, not PowerShell's error record.
        let out = run("", &dir.join("missing").join("0.wav"));
        let err = String::from_utf8_lossy(&out.stderr);
        println!("error: {}", err.trim());
        assert!(!out.status.success());
        assert!(!err.contains("FullyQualifiedErrorId"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
