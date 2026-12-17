//! Text-to-speech providers.
//!
//! Every provider synthesises one chunk at a time through a [`ChunkEngine`]
//! opened once per reading.

pub mod elevenlabs;
pub mod kokoro;
pub mod local;
pub mod openai;
pub mod piper;
mod warm;

use std::process::Command;

use crate::latency::{self, Stage, TraceId};
use crate::narrator;
use crate::reading::Interrupt;
use crate::settings::{Provider, Settings};
use crate::timeline::Pcm;
use crate::voice::Voice;
use tauri::AppHandle;

/// A provider ready to synthesise the chunks of one reading.
pub enum ChunkEngine {
    Piper(piper::Engine),
    Kokoro(kokoro::Engine),
    Openai(openai::Client),
    Elevenlabs(elevenlabs::Client),
    Local(local::Engine),
}

impl ChunkEngine {
    /// Open the engine for `settings.provider`.
    pub fn open(app: &AppHandle, settings: &Settings) -> Result<ChunkEngine, String> {
        match settings.provider {
            Provider::Piper => piper::Engine::open(app, settings).map(ChunkEngine::Piper),
            Provider::Kokoro => kokoro::Engine::open(app, settings).map(ChunkEngine::Kokoro),
            Provider::Openai => openai::Client::new(settings).map(ChunkEngine::Openai),
            Provider::Elevenlabs => elevenlabs::Client::new(settings).map(ChunkEngine::Elevenlabs),
            Provider::Local => local::Engine::open(settings).map(ChunkEngine::Local),
        }
    }
}

impl narrator::Engine for ChunkEngine {
    fn synthesize(&mut self, text: &str, trace: TraceId) -> Result<Pcm, String> {
        let pcm = match self {
            ChunkEngine::Piper(e) => e.synthesize(text),
            ChunkEngine::Kokoro(e) => e.synthesize(text, trace),
            ChunkEngine::Openai(c) => c.synthesize(text),
            ChunkEngine::Elevenlabs(c) => c.synthesize(text),
            ChunkEngine::Local(e) => e.synthesize(text),
        };
        // Kokoro marks this itself, before decoding.
        latency::mark(trace, Stage::Synth);
        pcm
    }

    fn set_speed(&mut self, speed: f32) {
        match self {
            ChunkEngine::Kokoro(e) => e.set_speed(speed),
            ChunkEngine::Openai(c) => c.set_speed(speed),
            ChunkEngine::Elevenlabs(c) => c.set_speed(speed),
            // Piper takes its speed when it starts; the System voice has its own.
            ChunkEngine::Piper(_) | ChunkEngine::Local(_) => {}
        }
    }

    /// Cloud requests can't be aborted, and Kokoro's are left to finish so
    /// the engine stays warm. Their result is discarded instead.
    fn interrupter(&self) -> Option<Interrupt> {
        match self {
            ChunkEngine::Piper(e) => Some(Box::new(e.killer())),
            ChunkEngine::Local(e) => Some(Box::new(e.killer())),
            _ => None,
        }
    }
}

/// Get the engine for `settings` ready ahead of a likely reading. See
/// [`Voice::prepare`].
// Kept so reader.rs needn't change while the reading pipeline is reworked.
pub fn prepare(settings: &Settings) {
    Voice::of(settings).prepare();
}

/// Keep a local engine from opening a console window on Windows.
fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Shorten an error body for display, on a character boundary.
fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((i, _)) => format!("{}…", &s[..i]),
    }
}

/// A short probe used by the "Test voice" button.
pub const SAMPLE_TEXT: &str = "This is a test of Vox. Selected text will be read to you like this.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
