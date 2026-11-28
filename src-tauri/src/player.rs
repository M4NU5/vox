//! Audio output for readings: plays a PCM timeline through rodio.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use rodio::{OutputStream, Sink};

use crate::narrator::Output;
use crate::timeline::{Shared, TimelineSource};

enum AudioCmd {
    Play(Arc<Shared>),
    Stop,
}

/// Owns the audio output thread.
pub struct Player {
    audio_tx: Mutex<Sender<AudioCmd>>,
}

impl Player {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<AudioCmd>();

        // Dedicated audio thread: the rodio OutputStream is not Send, so it must
        // live entirely on one thread. Commands arrive over the channel.
        std::thread::spawn(move || {
            let stream = OutputStream::try_default();
            let (_stream, handle) = match stream {
                Ok(s) => s,
                Err(e) => {
                    log::error!("audio output unavailable: {e}");
                    return;
                }
            };
            let mut current: Option<Sink> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    AudioCmd::Play(shared) => {
                        if let Some(s) = current.take() {
                            s.stop();
                        }
                        match Sink::try_new(&handle) {
                            Ok(sink) => {
                                sink.append(TimelineSource::new(shared));
                                current = Some(sink);
                            }
                            Err(e) => {
                                log::error!("create sink: {e}");
                                shared.with(|t| t.stop());
                            }
                        }
                    }
                    AudioCmd::Stop => {
                        if let Some(s) = current.take() {
                            s.stop();
                        }
                    }
                }
            }
        });

        Player {
            audio_tx: Mutex::new(tx),
        }
    }

    fn send(&self, cmd: AudioCmd) -> Result<(), String> {
        self.audio_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(cmd)
            .map_err(|_| "audio output unavailable".to_string())
    }
}

impl Output for Player {
    /// Audio appended to the timeline later is picked up as playback reaches it.
    fn play(&self, shared: Arc<Shared>) -> Result<(), String> {
        self.send(AudioCmd::Play(shared))
    }

    fn stop(&self) {
        let _ = self.send(AudioCmd::Stop);
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}
