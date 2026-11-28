//! Audio output for readings: plays a PCM timeline through rodio.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use rodio::{OutputStream, OutputStreamHandle, Sink};

use crate::narrator::{Output, Started};
use crate::timeline::{Shared, TimelineSource};

/// How long a play waits for the audio thread to start it. Long enough for a
/// sleeping Bluetooth headset to wake.
const PLAY_TIMEOUT: Duration = Duration::from_secs(6);

enum AudioCmd {
    /// Play, then say whether it started.
    Play(Arc<Shared>, Sender<Result<(), String>>),
    Stop,
}

/// Owns the audio output thread.
pub struct Player {
    audio_tx: Sender<AudioCmd>,
}

impl Player {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<AudioCmd>();

        // Dedicated audio thread: the rodio OutputStream is not Send, so it must
        // live entirely on one thread. Commands arrive over the channel. The
        // device is opened up front, and again on a later play if there was
        // none, so a device that turns up after launch is used. It doesn't
        // follow a change of default device once open.
        std::thread::spawn(move || {
            let mut output = open_output();
            let mut current: Option<Sink> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    AudioCmd::Play(shared, started) => {
                        if let Some(s) = current.take() {
                            s.stop();
                        }
                        if output.is_none() {
                            output = open_output();
                        }
                        let sink = output
                            .as_ref()
                            .ok_or_else(|| "no audio device".to_string())
                            .and_then(|(_, handle)| {
                                Sink::try_new(handle).map_err(|e| e.to_string())
                            });
                        let result = match sink {
                            Ok(sink) => {
                                sink.append(TimelineSource::new(shared));
                                current = Some(sink);
                                Ok(())
                            }
                            Err(e) => {
                                log::error!("create sink: {e}");
                                // A broken stream is reopened next time.
                                output = None;
                                Err(format!("audio output unavailable: {e}"))
                            }
                        };
                        let _ = started.send(result);
                    }
                    AudioCmd::Stop => {
                        if let Some(s) = current.take() {
                            s.stop();
                        }
                    }
                }
            }
        });

        Player { audio_tx: tx }
    }

    fn send(&self, cmd: AudioCmd) -> Result<(), String> {
        self.audio_tx
            .send(cmd)
            .map_err(|_| "audio output unavailable".to_string())
    }
}

fn open_output() -> Option<(OutputStream, OutputStreamHandle)> {
    OutputStream::try_default()
        .map_err(|e| log::error!("audio output unavailable: {e}"))
        .ok()
}

impl Output for Player {
    /// Audio appended to the timeline later is picked up as playback reaches it.
    fn play(&self, shared: Arc<Shared>) -> Started {
        let (started, result) = mpsc::channel();
        if let Err(e) = self.send(AudioCmd::Play(shared, started)) {
            return Box::new(move || Err(e));
        }
        // Bounded: a driver can hang while a device opens.
        Box::new(move || {
            result.recv_timeout(PLAY_TIMEOUT).map_err(|e| match e {
                RecvTimeoutError::Timeout => "the audio device took too long to open".to_string(),
                RecvTimeoutError::Disconnected => "audio output unavailable".to_string(),
            })?
        })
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
