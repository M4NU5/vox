//! Local system voice: no API key, works offline. Each chunk is rendered to
//! a WAV file by the platform's built-in speech tool, so the system voice
//! plays through the same reading as every other provider (pause, skip, the
//! pill). Shelling out avoids COM/threading pitfalls.
//!
//! * Windows: PowerShell + `System.Speech.Synthesis`
//! * macOS:   `say`
//! * Linux:   `espeak-ng` (or `espeak`)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::settings::Settings;
use crate::timeline::Pcm;

/// The system voice, opened for one reading.
pub struct Engine {
    voice: String,
    rate: i32,
    /// Holds each chunk's text and WAV while it renders.
    dir: PathBuf,
    next: u64,
    #[cfg(all(unix, not(target_os = "macos")))]
    exe: &'static str,
}

impl Engine {
    pub fn open(settings: &Settings) -> Result<Engine, String> {
        let dir = std::env::temp_dir().join(format!(
            "vox-system-voice-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).map_err(|e| format!("system voice temp dir: {e}"))?;
        Ok(Engine {
            voice: settings.local_voice.trim().to_string(),
            rate: settings.local_rate,
            dir,
            next: 0,
            #[cfg(all(unix, not(target_os = "macos")))]
            exe: espeak()?,
        })
    }

    pub fn synthesize(&mut self, text: &str) -> Result<Pcm, String> {
        let txt = self.dir.join(format!("{}.txt", self.next));
        let wav = self.dir.join(format!("{}.wav", self.next));
        self.next += 1;
        std::fs::write(&txt, text.as_bytes()).map_err(|e| format!("system voice text: {e}"))?;
        let out = self.render(&txt, &wav);
        let _ = std::fs::remove_file(&txt);
        let out = out?;
        let bytes = std::fs::read(&wav);
        let _ = std::fs::remove_file(&wav);
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty());
            return Err(match last {
                Some(line) => format!("the system voice failed: {}", line.trim()),
                None => format!("the system voice failed ({})", out.status),
            });
        }
        Pcm::decode(bytes.map_err(|e| format!("read system voice audio: {e}"))?)
    }

    #[cfg(windows)]
    fn render(&self, txt: &Path, wav: &Path) -> Result<Output, String> {
        let script = sapi_script(&self.voice, self.rate, txt, wav);
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        super::hide_console(&mut cmd);
        cmd.output()
            .map_err(|e| format!("PowerShell speech failed: {e}"))
    }

    #[cfg(target_os = "macos")]
    fn render(&self, txt: &Path, wav: &Path) -> Result<Output, String> {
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
        cmd.output().map_err(|e| format!("`say` failed: {e}"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn render(&self, txt: &Path, wav: &Path) -> Result<Output, String> {
        let mut cmd = Command::new(self.exe);
        if !self.voice.is_empty() {
            cmd.args(["-v", &self.voice]);
        }
        if self.rate != 0 {
            let wpm = (175 + self.rate * 15).clamp(80, 450);
            cmd.args(["-s", &wpm.to_string()]);
        }
        cmd.arg("-w").arg(wav).arg("-f").arg(txt);
        cmd.output()
            .map_err(|e| format!("{} failed: {e}", self.exe))
    }
}

/// A PowerShell script that renders `txt` to a 22.05 kHz 16-bit mono `wav`.
#[cfg(any(windows, test))]
fn sapi_script(voice: &str, rate: i32, txt: &Path, wav: &Path) -> String {
    let quote = |s: &str| s.replace('\'', "''");
    let voice_line = if voice.is_empty() {
        String::new()
    } else {
        format!("try {{ $s.SelectVoice('{}') }} catch {{}};", quote(voice))
    };
    format!(
        "$ErrorActionPreference = 'Stop'; \
         Add-Type -AssemblyName System.Speech; \
         $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
         $s.Rate = {rate}; {voice_line} \
         $f = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(22050, \
           [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, \
           [System.Speech.AudioFormat.AudioChannel]::Mono); \
         $s.SetOutputToWaveFile('{wav}', $f); \
         $s.Speak([IO.File]::ReadAllText('{txt}', [Text.Encoding]::UTF8)); \
         $s.Dispose()",
        rate = rate.clamp(-10, 10),
        wav = quote(&wav.to_string_lossy()),
        txt = quote(&txt.to_string_lossy()),
    )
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

    #[test]
    fn sapi_script_quotes_paths_and_voice() {
        let s = sapi_script(
            "O'Brien",
            15,
            Path::new(r"C:\it's\a.txt"),
            Path::new(r"C:\b.wav"),
        );
        assert!(s.contains("SelectVoice('O''Brien')"));
        assert!(s.contains(r"ReadAllText('C:\it''s\a.txt'"));
        assert!(s.contains("$s.Rate = 10;"));
    }

    /// Renders a chunk with the real Windows voice through the script the
    /// engine runs, then decodes it as a reading would. Runs from WSL.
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
            .join(format!("vox-system-voice-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (txt, wav) = (dir.join("0.txt"), dir.join("0.wav"));
        std::fs::write(&txt, "This is a test of Vox. Naïve café text.").unwrap();

        let script = sapi_script("", 0, &win(&txt), &win(&wav));
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let pcm = Pcm::decode(std::fs::read(&wav).unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((pcm.sample_rate, pcm.channels), (22_050, 1));
        let secs = pcm.duration().as_secs_f32();
        println!("rendered {secs:.2} s of audio");
        assert!(secs > 1.0, "{secs}");
        assert!(pcm.samples.iter().any(|&s| s.abs() > 1000), "audible");
    }
}
