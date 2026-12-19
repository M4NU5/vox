//! Audio output for readings: plays a PCM timeline through rodio.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{cpal, OutputStream, OutputStreamHandle, Sink};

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
    /// `chosen` gives the saved output device's name, or "" for the system
    /// default. It's asked again before each play.
    pub fn new(chosen: impl Fn() -> String + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<AudioCmd>();

        // Dedicated audio thread: the rodio OutputStream is not Send, so it must
        // live entirely on one thread. Commands arrive over the channel. The
        // device is opened up front, and each play checks it again: if the
        // chosen device, or Windows' default, has changed, or there was none,
        // it reopens, so a read always goes to the device it should.
        std::thread::spawn(move || {
            let mut output = open_output(output_device(&chosen()));
            let mut current: Option<Sink> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    AudioCmd::Play(shared, started) => {
                        if let Some(s) = current.take() {
                            s.stop();
                        }
                        let device = output_device(&chosen());
                        let open_name = output.as_ref().map(|o| o.name.as_str());
                        if needs_reopen(open_name, device.as_ref().map(|(_, n)| n.as_str())) {
                            // Drop the old stream before opening the new one.
                            drop(output.take());
                            output = open_output(device);
                        }
                        let sink = output
                            .as_ref()
                            .ok_or_else(|| "no audio device".to_string())
                            .and_then(|o| Sink::try_new(&o.handle).map_err(|e| e.to_string()));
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

/// An open output stream and the name of the device it plays to.
struct Opened {
    _stream: OutputStream,
    handle: OutputStreamHandle,
    name: String,
}

/// The output devices to offer, by name, and the system default's name.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct OutputDevices {
    pub default: Option<String>,
    pub devices: Vec<String>,
}

/// Lists the output devices connected now.
pub fn list_output_devices() -> OutputDevices {
    let host = cpal::default_host();
    let default = host.default_output_device().and_then(|d| d.name().ok());
    // Two devices with one name can't be told apart, so list it once.
    let mut devices: Vec<String> = Vec::new();
    for name in host
        .output_devices()
        .into_iter()
        .flatten()
        .filter_map(|d| d.name().ok())
    {
        if !devices.contains(&name) {
            devices.push(name);
        }
    }
    OutputDevices { default, devices }
}

/// The device a read should play on: the one named `chosen` if it's
/// connected, else the system's current default.
fn output_device(chosen: &str) -> Option<(cpal::Device, String)> {
    let host = cpal::default_host();
    if !chosen.is_empty() {
        let found = host
            .output_devices()
            .ok()
            .and_then(|mut ds| ds.find(|d| d.name().is_ok_and(|n| n == chosen)));
        match found {
            Some(device) => return Some((device, chosen.to_string())),
            None => log::warn!("{chosen} is not connected; using the default output"),
        }
    }
    let device = host.default_output_device()?;
    let name = device.name().unwrap_or_default();
    Some((device, name))
}

/// Whether to reopen the output before a play. A failed device lookup keeps
/// whatever is open rather than dropping working audio.
fn needs_reopen(open: Option<&str>, default: Option<&str>) -> bool {
    match (open, default) {
        (None, _) => true,
        (Some(open), Some(default)) => open != default,
        (Some(_), None) => false,
    }
}

fn open_output(device: Option<(cpal::Device, String)>) -> Option<Opened> {
    let Some((device, name)) = device else {
        log::error!("audio output unavailable: no output device");
        return None;
    };
    match OutputStream::try_from_device(&device) {
        Ok((stream, handle)) => {
            log::info!("audio output: {name}");
            Some(Opened {
                _stream: stream,
                handle,
                name,
            })
        }
        Err(e) => {
            log::error!("audio output unavailable on {name}: {e}");
            None
        }
    }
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

#[cfg(test)]
mod tests {
    use super::needs_reopen;

    #[test]
    fn opens_when_nothing_is_open() {
        assert!(needs_reopen(None, Some("Speakers (FiiO Q1)")));
        assert!(needs_reopen(None, None));
    }

    #[test]
    fn reopens_when_the_default_changes() {
        assert!(needs_reopen(
            Some("Speakers (Jabra SPEAK 510 USB)"),
            Some("Speakers (FiiO Q1)")
        ));
    }

    #[test]
    fn keeps_the_stream_when_the_default_is_unchanged_or_unknown() {
        assert!(!needs_reopen(
            Some("Speakers (FiiO Q1)"),
            Some("Speakers (FiiO Q1)")
        ));
        assert!(!needs_reopen(Some("Speakers (FiiO Q1)"), None));
    }
}
