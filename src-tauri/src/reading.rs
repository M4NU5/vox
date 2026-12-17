//! One reading: synthesises chunks a little ahead of playback into a shared
//! timeline, and exposes pause, skip and stop.
//!
//! States, as seen by the hotkeys: no reading (idle) -> Loading -> Playing <->
//! Paused -> Finished (idle again). Stop moves any state to Finished and
//! cancels synthesis that hasn't happened yet. A change of speed re-makes
//! the audio after the chunk playing now.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::timeline::{Pcm, Shared, State};

/// Chunks synthesised ahead of the one playing.
pub const LOOKAHEAD: usize = 2;
/// How far the skip hotkeys jump.
pub const SKIP: Duration = Duration::from_secs(5);

/// How a reading ended.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Finished,
    Stopped,
    /// Synthesis failed. Audio made before the failure was still played.
    Failed(String),
}

pub type Interrupt = Box<dyn FnOnce() + Send>;

/// Turns one chunk into audio. The speed is `Some` when it changed since the
/// last call: the engine reads at it from then on.
pub trait Synth: FnMut(&str, Option<f32>) -> Result<Pcm, String> + Send + 'static {}
impl<F: FnMut(&str, Option<f32>) -> Result<Pcm, String> + Send + 'static> Synth for F {}

pub struct Reading {
    pub id: u64,
    pub shared: Arc<Shared>,
    cancelled: AtomicBool,
    interrupt: Mutex<Option<Interrupt>>,
    /// A speed the worker hasn't passed to the engine yet.
    speed: Mutex<Option<f32>>,
    /// Bumped by each change of speed, under the timeline lock. A chunk
    /// synthesised across a bump is at the old speed, so it's dropped.
    respeeds: AtomicU64,
    /// Synthesis failed, so no more audio will be made.
    failed: AtomicBool,
}

impl Reading {
    /// Start synthesising `chunks` in order on a worker thread. `synth` turns
    /// one chunk into audio; `interrupt` aborts a call to it in progress.
    /// `done` runs on the worker thread once playback has ended.
    pub fn start<S, D>(
        chunks: Vec<String>,
        synth: S,
        interrupt: Option<Interrupt>,
        done: D,
    ) -> Arc<Reading>
    where
        S: Synth,
        D: FnOnce(&Reading, Outcome) + Send + 'static,
    {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let reading = Arc::new(Reading {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            shared: Shared::new(),
            cancelled: AtomicBool::new(false),
            interrupt: Mutex::new(interrupt),
            speed: Mutex::new(None),
            respeeds: AtomicU64::new(0),
            failed: AtomicBool::new(false),
        });
        let r = reading.clone();
        std::thread::spawn(move || {
            let outcome = r.run(chunks, synth);
            match &outcome {
                Outcome::Failed(e) => {
                    log::info!("reading {}: Failed({})", r.id, crate::logging::loggable(e))
                }
                other => log::info!("reading {}: {other:?}", r.id),
            }
            done(&r, outcome);
        });
        reading
    }

    fn run<S: Synth>(&self, chunks: Vec<String>, mut synth: S) -> Outcome {
        let started = Instant::now();
        log::info!("reading {}: {} chunks", self.id, chunks.len());
        while let Some((i, respeeds)) = self.next_chunk(chunks.len()) {
            let text = &chunks[i];
            let speed = self.speed.lock().unwrap_or_else(|e| e.into_inner()).take();
            let t = Instant::now();
            let result = synth(text, speed);
            if self.is_cancelled() {
                return Outcome::Stopped;
            }
            // The speed changed while this chunk was made: make it again.
            let stale = || self.respeeds.load(Ordering::SeqCst) != respeeds;
            match result {
                Ok(pcm) => {
                    let secs = pcm.duration().as_secs_f32();
                    let kept = self.shared.with(|t| {
                        let kept = !stale();
                        if kept {
                            t.push(pcm);
                        }
                        kept
                    });
                    if !kept {
                        log::info!("reading {}: chunk {i} dropped for a new speed", self.id);
                        continue;
                    }
                    log::info!(
                        "reading {}: chunk {i} ({} chars) -> {secs:.2}s audio in {} ms{}",
                        self.id,
                        text.chars().count(),
                        t.elapsed().as_millis(),
                        if i == 0 {
                            format!(", first audio after {} ms", started.elapsed().as_millis())
                        } else {
                            String::new()
                        }
                    );
                }
                Err(e) => {
                    // Under the timeline lock, so a speed change can't undo it.
                    let failed = self.shared.with(|t| {
                        let failed = !stale();
                        if failed {
                            self.failed.store(true, Ordering::SeqCst);
                            t.complete();
                        }
                        failed
                    });
                    if !failed {
                        continue;
                    }
                    // Stopped before the audio made so far ran out: whoever
                    // stopped it has moved on, so the failure is old news.
                    if !self.wait_until_finished() {
                        return Outcome::Stopped;
                    }
                    return Outcome::Failed(e);
                }
            }
        }
        if self.is_cancelled() {
            Outcome::Stopped
        } else {
            Outcome::Finished
        }
    }

    /// Block until there is room for another chunk: fewer than
    /// [`LOOKAHEAD`] wait after the current one. Returns its index and the
    /// speed changes so far, or `None` once the reading has ended. With every
    /// chunk made, it marks the timeline complete and waits, since a change
    /// of speed can drop chunks to make again.
    fn next_chunk(&self, total: usize) -> Option<(usize, u64)> {
        let mut t = self
            .shared
            .timeline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if t.state() == State::Finished || self.is_cancelled() {
                return None;
            }
            let next = t.len();
            if next >= total {
                if !t.is_complete() {
                    t.complete();
                    self.shared.changed.notify_all();
                }
            } else if t.chunks_ahead() <= LOOKAHEAD {
                return Some((next, self.respeeds.load(Ordering::SeqCst)));
            }
            t = self
                .shared
                .changed
                .wait(t)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block until playback ends. True if it played out rather than stopped.
    fn wait_until_finished(&self) -> bool {
        let mut t = self
            .shared
            .timeline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while t.state() != State::Finished && !self.is_cancelled() {
            t = self
                .shared
                .changed
                .wait(t)
                .unwrap_or_else(|e| e.into_inner());
        }
        !self.is_cancelled()
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> State {
        self.shared.with(|t| t.state())
    }

    /// Still playing, paused or loading.
    pub fn is_active(&self) -> bool {
        !self.is_cancelled() && self.state() != State::Finished
    }

    /// Pause if playing or loading, resume if paused. Returns the new state.
    pub fn toggle_pause(&self) -> State {
        self.shared.with(|t| {
            let pause = t.state() != State::Paused;
            t.set_paused(pause);
            t.state()
        })
    }

    /// Skip [`SKIP`] forward or back. Returns the new position and how much
    /// audio exists so far.
    pub fn skip(&self, forward: bool) -> (Duration, Duration) {
        self.shared.with(|t| {
            t.skip(SKIP, forward);
            (t.position(), t.buffered())
        })
    }

    /// Read at `speed` from the chunk after the one playing now: the audio
    /// made ahead of it is dropped and made again. Does nothing once
    /// synthesis has failed, as nothing would replace what is dropped.
    pub fn set_speed(&self, speed: f32) {
        *self.speed.lock().unwrap_or_else(|e| e.into_inner()) = Some(speed);
        let dropped = self.shared.with(|t| {
            // Checked under the timeline lock, which the worker holds to fail.
            if self.failed.load(Ordering::SeqCst) {
                return None;
            }
            self.respeeds.fetch_add(1, Ordering::SeqCst);
            Some(t.drop_ahead())
        });
        let Some(dropped) = dropped else { return };
        log::info!(
            "reading {}: speed {speed}, {dropped} chunks to make again",
            self.id
        );
    }

    /// End the reading and cancel any synthesis not yet done.
    pub fn stop(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.shared.with(|t| t.stop());
        let interrupt = self
            .interrupt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(f) = interrupt {
            f();
        }
    }
}

/// The current reading, plus a generation bumped by every stop, so a start
/// that was still opening its engine can tell it has been cancelled.
#[derive(Default)]
pub struct Slot {
    generation: u64,
    current: Option<Arc<Reading>>,
    /// A start of this generation is opening its engine.
    opening: bool,
}

impl Slot {
    /// Stop the current reading. Returns the new generation, which a start
    /// that begins now passes to [`Slot::install`].
    pub fn stop(&mut self) -> u64 {
        self.generation += 1;
        self.opening = false;
        if let Some(reading) = self.current.take() {
            reading.stop();
        }
        self.generation
    }

    /// Run `start` and make its reading current, unless a stop (or a newer
    /// start) happened since `generation`. Dropping an unused `start` drops
    /// the engine it holds.
    pub fn install(
        &mut self,
        generation: u64,
        start: impl FnOnce() -> Arc<Reading>,
    ) -> Option<Arc<Reading>> {
        if generation != self.generation {
            return None;
        }
        self.opening = false;
        let reading = start();
        if let Some(old) = self.current.replace(reading.clone()) {
            old.stop();
        }
        Some(reading)
    }

    pub fn current(&self) -> Option<Arc<Reading>> {
        self.current.clone()
    }

    /// Say whether the start of `generation` is opening its engine. Does
    /// nothing once a stop or newer start has replaced it.
    pub fn set_opening(&mut self, generation: u64, opening: bool) {
        if self.is_current(generation) {
            self.opening = opening;
        }
    }

    /// A start is opening its engine, which can take a while: a cold model
    /// load, or a first download.
    pub fn is_opening(&self) -> bool {
        self.opening
    }

    /// No stop (or newer start) has happened since `generation`.
    pub fn is_current(&self, generation: u64) -> bool {
        generation == self.generation
    }

    /// Forget the reading `id` if it is still the current one. False if a
    /// stop or a newer reading replaced it first.
    pub fn clear(&mut self, id: u64) -> bool {
        let current = self.current.as_ref().is_some_and(|r| r.id == id);
        if current {
            self.current = None;
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::TimelineSource;
    use std::sync::mpsc;

    const WAIT: Duration = Duration::from_secs(5);

    /// 100 ms of non-zero audio at 1 kHz.
    fn clip() -> Pcm {
        Pcm {
            samples: vec![7; 100],
            sample_rate: 1000,
            channels: 1,
        }
    }

    fn chunks(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("chunk {i}")).collect()
    }

    /// Poll `f` until it holds or the wait runs out.
    fn eventually(f: impl Fn() -> bool) -> bool {
        eventually_within(WAIT, f)
    }

    fn eventually_within(wait: Duration, f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    type BoxedSynth = Box<dyn FnMut(&str, Option<f32>) -> Result<Pcm, String> + Send>;

    /// A fake engine that records which chunks it was asked for.
    fn recording_synth() -> (Arc<Mutex<Vec<String>>>, BoxedSynth) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let synth = move |text: &str, _: Option<f32>| {
            c.lock().unwrap().push(text.to_string());
            Ok(clip())
        };
        (calls, Box::new(synth))
    }

    fn done_channel() -> (
        mpsc::Receiver<Outcome>,
        impl FnOnce(&Reading, Outcome) + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        (rx, move |_: &Reading, o: Outcome| {
            let _ = tx.send(o);
        })
    }

    #[test]
    fn synthesises_only_lookahead_chunks_ahead_of_playback() {
        let (calls, synth) = recording_synth();
        let (_rx, done) = done_channel();
        let r = Reading::start(chunks(6), synth, None, done);
        // Nothing is playing: the current chunk plus LOOKAHEAD more, then wait.
        assert!(eventually(|| calls.lock().unwrap().len() == LOOKAHEAD + 1));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(calls.lock().unwrap().len(), LOOKAHEAD + 1);
        // Play past the first chunk: exactly one more is synthesised.
        let mut src = TimelineSource::new(r.shared.clone());
        src.by_ref().take(101).for_each(drop);
        assert!(eventually(|| calls.lock().unwrap().len() == LOOKAHEAD + 2));
        assert_eq!(calls.lock().unwrap()[..2], ["chunk 0", "chunk 1"]);
        r.stop();
    }

    #[test]
    fn plays_to_the_end_then_reports_finished() {
        let (_calls, synth) = recording_synth();
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(5), synth, None, done);
        assert!(eventually(|| r.state() == State::Playing));
        let played: Vec<i16> = TimelineSource::new(r.shared.clone())
            .filter(|&s| s != 0)
            .collect();
        assert_eq!(played.len(), 500);
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));
        assert!(!r.is_active());
    }

    #[test]
    fn stop_cancels_pending_synthesis() {
        // The engine blocks until released, like a slow network request.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let synth = move |_: &str, _: Option<f32>| {
            *c.lock().unwrap() += 1;
            let _ = release_rx.recv();
            Ok(clip())
        };
        let interrupted = Arc::new(AtomicBool::new(false));
        let i = interrupted.clone();
        let interrupt: Interrupt = Box::new(move || i.store(true, Ordering::SeqCst));
        let (rx, done) = done_channel();

        let r = Reading::start(chunks(10), synth, Some(interrupt), done);
        assert!(eventually(|| *calls.lock().unwrap() == 1));
        r.stop();
        assert!(interrupted.load(Ordering::SeqCst));
        drop(release_tx);
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Stopped));
        assert_eq!(*calls.lock().unwrap(), 1, "no chunk after stop");
        assert_eq!(
            r.shared.with(|t| t.buffered()),
            Duration::ZERO,
            "result discarded"
        );
        assert_eq!(r.state(), State::Finished);
    }

    #[test]
    fn a_failed_chunk_plays_what_exists_then_reports_the_error() {
        let mut n = 0;
        let synth = move |_: &str, _: Option<f32>| {
            n += 1;
            if n == 3 {
                Err("network down".to_string())
            } else {
                Ok(clip())
            }
        };
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(6), synth, None, done);
        let played = TimelineSource::new(r.shared.clone())
            .filter(|&s| s != 0)
            .count();
        assert_eq!(played, 200);
        assert_eq!(
            rx.recv_timeout(WAIT),
            Ok(Outcome::Failed("network down".into()))
        );
    }

    #[test]
    fn hotkey_states_follow_loading_playing_paused() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let synth = move |_: &str, _: Option<f32>| {
            let _ = release_rx.recv();
            Ok(clip())
        };
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(2), synth, None, done);
        assert_eq!(r.state(), State::Loading);
        release_tx.send(()).unwrap();
        assert!(eventually(|| r.state() == State::Playing));
        assert_eq!(r.toggle_pause(), State::Paused);
        assert!(r.is_active());
        assert_eq!(r.toggle_pause(), State::Playing);
        r.stop();
        assert!(!r.is_active());
        drop(release_tx);
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Stopped));
    }

    #[test]
    fn skip_moves_by_five_seconds_across_chunks() {
        let long = || Pcm {
            samples: vec![1; 4_000],
            sample_rate: 1000,
            channels: 1,
        };
        let (rx, done) = done_channel();
        let r = Reading::start(
            chunks(3),
            move |_: &str, _: Option<f32>| Ok(long()),
            None,
            done,
        );
        assert!(eventually(
            || r.shared.with(|t| t.buffered()) == Duration::from_secs(12)
        ));
        assert_eq!(r.skip(true).0, Duration::from_secs(5));
        assert_eq!(r.skip(true).0, Duration::from_secs(10));
        assert_eq!(r.skip(false).0, Duration::from_secs(5));
        r.stop();
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Stopped));
    }

    /// A fake engine that records each chunk with the speed it was read at.
    type SpeedCalls = Arc<Mutex<Vec<(String, f32)>>>;

    fn speed_synth(ms: usize) -> (SpeedCalls, BoxedSynth) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let mut speed = 1.0;
        let synth = move |text: &str, new: Option<f32>| {
            speed = new.unwrap_or(speed);
            c.lock().unwrap().push((text.to_string(), speed));
            Ok(Pcm {
                samples: vec![7; ms],
                sample_rate: 1000,
                channels: 1,
            })
        };
        (calls, Box::new(synth))
    }

    #[test]
    fn a_new_speed_remakes_the_chunks_after_the_one_playing() {
        let (calls, synth) = speed_synth(100);
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(6), synth, None, done);
        assert!(eventually(|| calls.lock().unwrap().len() == LOOKAHEAD + 1));
        // Halfway through chunk 0, chunks 1 and 2 are already made.
        let mut src = TimelineSource::new(r.shared.clone());
        src.by_ref().take(50).for_each(drop);
        r.set_speed(1.6);
        let played: Vec<i16> = src.filter(|&s| s != 0).collect();
        assert_eq!(played.len(), 550, "chunk 0 kept, the rest played once");
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));
        let calls = calls.lock().unwrap();
        let after: Vec<_> = calls.iter().skip(LOOKAHEAD + 1).cloned().collect();
        let want: Vec<_> = (1..6).map(|i| (format!("chunk {i}"), 1.6)).collect();
        assert_eq!(after, want, "chunks 1 on made again at the new speed");
    }

    #[test]
    fn a_new_speed_after_every_chunk_is_made_makes_them_again() {
        let (calls, synth) = speed_synth(100);
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(2), synth, None, done);
        assert!(eventually(|| r.shared.with(|t| t.is_complete())));
        let mut src = TimelineSource::new(r.shared.clone());
        src.by_ref().take(50).for_each(drop);
        r.set_speed(2.0);
        assert!(eventually(|| calls.lock().unwrap().len() == 3));
        assert_eq!(calls.lock().unwrap()[2], ("chunk 1".to_string(), 2.0));
        assert_eq!(src.filter(|&s| s != 0).count(), 150);
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));
    }

    #[test]
    fn a_chunk_made_across_a_speed_change_is_made_again() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let synth = move |text: &str, speed: Option<f32>| {
            c.lock().unwrap().push((text.to_string(), speed));
            let _ = release_rx.recv();
            Ok(clip())
        };
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(1), synth, None, done);
        assert!(eventually(|| calls.lock().unwrap().len() == 1));
        r.set_speed(1.4);
        drop(release_tx);
        let played = TimelineSource::new(r.shared.clone())
            .filter(|&s| s != 0)
            .count();
        assert_eq!(played, 100, "only the remade chunk plays");
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));
        let calls = calls.lock().unwrap();
        assert_eq!(calls[1], ("chunk 0".to_string(), Some(1.4)));
    }

    #[test]
    fn a_new_speed_while_paused_before_any_sound_remakes_the_first_chunk() {
        let (calls, synth) = speed_synth(100);
        let (rx, done) = done_channel();
        let r = Reading::start(chunks(2), synth, None, done);
        assert_eq!(r.toggle_pause(), State::Paused);
        assert!(eventually(|| calls.lock().unwrap().len() == 2));
        r.set_speed(1.8);
        assert!(eventually(|| calls.lock().unwrap().len() == 4));
        assert_eq!(calls.lock().unwrap()[2], ("chunk 0".to_string(), 1.8));
        r.toggle_pause();
        let played = TimelineSource::new(r.shared.clone())
            .filter(|&s| s != 0)
            .count();
        assert_eq!(played, 200);
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));
    }

    fn idle_reading() -> Arc<Reading> {
        let (_calls, synth) = recording_synth();
        Reading::start(chunks(3), synth, None, |_: &Reading, _: Outcome| {})
    }

    #[test]
    fn a_start_cancelled_while_opening_its_engine_never_begins() {
        let mut slot = Slot::default();
        let generation = slot.stop(); // a start begins
        slot.stop(); // Stop is pressed while it opens its engine
        assert!(slot
            .install(generation, || panic!("must not start"))
            .is_none());
        assert!(slot.current().is_none());
    }

    #[test]
    fn a_newer_start_stops_the_reading_it_replaces() {
        let mut slot = Slot::default();
        let first = slot.stop();
        let a = slot.install(first, idle_reading).unwrap();
        // A second start, racing the first, stops it before installing.
        let second = slot.stop();
        assert!(!a.is_active());
        let b = slot.install(second, idle_reading).unwrap();
        assert!(b.is_active());
        // The first reading finishing late doesn't clear the second.
        assert!(!slot.clear(a.id));
        assert_eq!(slot.current().map(|r| r.id), Some(b.id));
        slot.stop();
        assert!(!b.is_active());
    }

    fn var(k: &str) -> String {
        std::env::var(k).unwrap_or_else(|_| panic!("set {k}"))
    }

    /// Renders a real passage through the real pipeline (chunker, a warm
    /// engine from `open`, reading worker, timeline source) and reports, per
    /// chunk, when its audio was ready versus when real-time playback would
    /// need it. Opening the engine counts towards the first audio.
    ///
    /// `VOX_RENDER_TEXT` (input file) and `VOX_RENDER_WAV` (output)
    /// must be set.
    fn render_passage<O, S>(open: O)
    where
        O: FnOnce() -> S,
        S: Synth,
    {
        use rodio::Source;
        use std::io::Write;

        let text = std::fs::read_to_string(var("VOX_RENDER_TEXT")).unwrap();
        let chunks = crate::chunker::chunk(&text);
        let n = chunks.len();

        let started = Instant::now();
        let mut engine = open();
        let ready = Arc::new(Mutex::new(Vec::new()));
        let r2 = ready.clone();
        let synth = move |chunk: &str, speed: Option<f32>| {
            let pcm = engine(chunk, speed);
            r2.lock().unwrap().push(started.elapsed());
            pcm
        };
        let (rx, done) = done_channel();
        let r = Reading::start(chunks, synth, None, done);

        // Play like a device that never underruns: before the source refills,
        // wait until the timeline has audio past the cursor (or is complete).
        // A slow engine's first chunk can take longer than WAIT.
        assert!(eventually_within(Duration::from_secs(60), || r
            .shared
            .with(|t| t.buffered())
            > Duration::ZERO));
        let first_audio = started.elapsed();
        let mut src = TimelineSource::new(r.shared.clone());
        let rate = src.sample_rate();
        let mut samples: Vec<i16> = Vec::new();
        loop {
            if src.current_frame_len() == Some(1) {
                assert!(eventually(|| r.state() != State::Loading));
            }
            match src.next() {
                Some(s) => samples.push(s),
                None => break,
            }
        }
        assert_eq!(rx.recv_timeout(WAIT), Ok(Outcome::Finished));

        let mut wav =
            std::io::BufWriter::new(std::fs::File::create(var("VOX_RENDER_WAV")).unwrap());
        let data_len = (samples.len() * 2) as u32;
        wav.write_all(b"RIFF").unwrap();
        wav.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        wav.write_all(b"WAVEfmt ").unwrap();
        for v in [16u32, 1 | (1 << 16), rate, rate * 2, 2 | (16 << 16)] {
            wav.write_all(&v.to_le_bytes()).unwrap();
        }
        wav.write_all(b"data").unwrap();
        wav.write_all(&data_len.to_le_bytes()).unwrap();
        for s in &samples {
            wav.write_all(&s.to_le_bytes()).unwrap();
        }
        wav.flush().unwrap();

        // Chunk i is needed once everything before it has played in real time.
        let ready = ready.lock().unwrap();
        let durations: Vec<Duration> = r.shared.with(|t| t.chunk_durations());
        let mut needed = first_audio;
        let mut worst = Duration::MAX;
        for (i, at) in ready.iter().enumerate() {
            if i > 0 {
                needed += durations[i - 1];
                worst = worst.min(needed.saturating_sub(*at));
                assert!(
                    *at <= needed,
                    "chunk {i} ready at {at:?}, needed at {needed:?}"
                );
            }
        }
        let audio = Duration::from_secs_f64(samples.len() as f64 / f64::from(rate));
        println!(
            "chunks={n} first_audio_ms={} synth_total_ms={} audio_s={:.1} min_headroom_ms={}",
            first_audio.as_millis(),
            ready.last().unwrap().as_millis(),
            audio.as_secs_f64(),
            worst.as_millis()
        );
    }

    /// Also needs `VOX_PIPER_EXE` and `VOX_PIPER_MODEL`.
    #[test]
    #[ignore = "needs a Piper binary, a voice and a text file"]
    fn render_passage_with_piper() {
        use crate::tts::piper::Engine;
        render_passage(|| {
            let exe = var("VOX_PIPER_EXE");
            let model = var("VOX_PIPER_MODEL");
            let mut engine = Engine::spawn(exe.as_ref(), model.as_ref(), 1.0).unwrap();
            move |chunk: &str, _: Option<f32>| engine.synthesize(chunk)
        });
    }

    /// Also needs `VOX_ENGINE_EXE` and `VOX_KOKORO_MODEL`.
    /// `VOX_RENDER_SPEED` sets the speed (default 1).
    #[test]
    #[ignore = "needs vox-engine, the Kokoro model and a text file"]
    fn render_passage_with_kokoro() {
        use crate::tts::kokoro::{engine_exe, Engine};
        render_passage(|| {
            let model = var("VOX_KOKORO_MODEL");
            let speed = std::env::var("VOX_RENDER_SPEED").map_or(1.0, |s| s.parse().unwrap());
            let mut engine =
                Engine::spawn(&engine_exe().unwrap(), model.as_ref(), "af_heart", speed).unwrap();
            move |chunk: &str, _: Option<f32>| {
                engine.synthesize(chunk, crate::latency::TraceId::NONE)
            }
        });
    }
}
