//! The Narrator: what is being read aloud right now.
//!
//! It owns the one current [`Reading`], the audio output that plays it, and
//! how a failure is reported. Every way in (read key, tap key, tray, pill,
//! settings) goes through its interface: [`Narrator::read`], [`Narrator::stop`],
//! [`Narrator::toggle_pause`], [`Narrator::skip`] and [`Narrator::peek`].
//!
//! It knows nothing about Tauri. What the app does when a reading starts,
//! ends or fails goes out through a [`Listener`], and audio goes out through
//! an [`Output`], so tests run it with fakes.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use crate::chunker;
use crate::latency::{self, Stage, TraceId};
use crate::reading::{Interrupt, Outcome, Reading, Slot};
use crate::timeline::{Pcm, Shared, State};

/// An opened voice that turns one chunk of text into audio.
pub trait Engine: Send + 'static {
    /// Speak `text`, marking its stages on read `trace`'s timing.
    fn synthesize(&mut self, text: &str, trace: TraceId) -> Result<Pcm, String>;

    /// Read at `speed` from the next chunk on. Engines that can't change
    /// speed mid-reading ignore it; see [`crate::settings::Provider::live_speed`].
    fn set_speed(&mut self, _speed: f32) {}

    /// Something that interrupts a synthesis in progress, if the engine can.
    fn interrupter(&self) -> Option<Interrupt> {
        None
    }
}

/// Waits for a play to start. An error means nothing will be heard.
pub type Started = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Where a reading's audio is played. Called with the Narrator's lock held,
/// so it must return promptly and not call back into the Narrator.
pub trait Output: Send + Sync {
    /// Play `shared` from its cursor, replacing anything playing. Opening a
    /// device can be slow, so the wait is returned rather than done here,
    /// and the Narrator waits with its lock released.
    fn play(&self, shared: Arc<Shared>) -> Started;
    fn stop(&self);
}

/// What the app does as readings come and go. Never called with the
/// Narrator's lock held, so it may call back into the Narrator.
pub trait Listener: Send + Sync {
    /// A reading started or ended (on its own, stopped or failed).
    fn changed(&self);
    /// A reading could not start, or failed part way. Called once per failure.
    fn failed(&self, error: &str);
}

/// What the reading pill needs to draw a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Peek {
    pub state: State,
    pub buffered: Duration,
    pub position: Duration,
    pub level: f32,
}

pub struct Narrator {
    slot: Mutex<Slot>,
    output: Box<dyn Output>,
    listener: Box<dyn Listener>,
}

impl Narrator {
    pub fn new(output: impl Output + 'static, listener: impl Listener + 'static) -> Arc<Self> {
        Arc::new(Narrator {
            slot: Mutex::default(),
            output: Box::new(output),
            listener: Box::new(listener),
        })
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read `text` aloud with the engine `open` returns, replacing anything
    /// being read. Blocks while the engine opens, which can take minutes on
    /// a first download, so call it off the main thread. A stop or another
    /// read during that time cancels this one.
    pub fn read<E: Engine>(
        self: &Arc<Self>,
        text: &str,
        open: impl FnOnce() -> Result<E, String>,
        trace: TraceId,
    ) {
        // The reading this replaces tells the listener it ended.
        let generation = self.halt();
        self.slot().set_opening(generation, true);

        // Installing the reading ends the opening, as does a stop.
        let mut engine = match open().inspect_err(|_| self.slot().set_opening(generation, false)) {
            Ok(engine) => engine,
            // A stop or newer read since makes this failure old news.
            Err(e) if !self.slot().is_current(generation) => {
                latency::cancel(trace);
                return log::info!(
                    "engine failed to open after the read was cancelled: {}",
                    crate::logging::loggable(&e)
                );
            }
            Err(e) => return self.fail(trace, &e),
        };
        latency::mark(trace, Stage::Open);

        let interrupt = engine.interrupter();
        let text = text.to_string();
        let narrator = Arc::downgrade(self);
        let start = move || {
            let chunks = chunker::chunk(&text);
            latency::mark(trace, Stage::Chunk);
            let synth = move |chunk: &str, speed: Option<f32>| {
                if let Some(speed) = speed {
                    engine.set_speed(speed);
                }
                let pcm = engine.synthesize(chunk, trace);
                latency::mark(trace, Stage::Decode);
                pcm
            };
            let reading = Reading::start(chunks, synth, interrupt, move |reading, outcome| {
                finished(&narrator, reading, outcome)
            });
            reading.shared.set_trace(trace);
            reading
        };
        // Play is sent under the slot lock, as Stop is in `halt`, so the
        // output gets them in the same order as the slot changes.
        let installed = {
            let mut slot = self.slot();
            slot.install(generation, start).map(|reading| {
                let played = self.output.play(reading.shared.clone());
                (reading, played)
            })
        };
        let Some((reading, started)) = installed else {
            log::info!("start cancelled while opening the engine");
            return;
        };
        match started() {
            Ok(()) => self.listener.changed(),
            Err(e) => {
                // Its `finished` sees a stop, so the failure is reported here,
                // unless a stop or newer read has since replaced it.
                reading.stop();
                if self.slot().is_current(generation) {
                    self.fail(trace, &e);
                } else {
                    latency::cancel(trace);
                }
            }
        }
    }

    /// Stop the current reading and cancel any read still opening its engine.
    pub fn stop(&self) {
        latency::cancel_any();
        self.halt();
        self.listener.changed();
    }

    /// Stop everything. Returns the generation a new read installs under.
    fn halt(&self) -> u64 {
        let mut slot = self.slot();
        let generation = slot.stop();
        self.output.stop();
        generation
    }

    fn fail(&self, trace: TraceId, error: &str) {
        latency::cancel(trace);
        self.listener.failed(error);
        self.listener.changed();
    }

    /// The reading still playing, paused or loading, if any. Private: its
    /// `stop` would get around the Output and the Listener.
    fn current(&self) -> Option<Arc<Reading>> {
        let current = self.slot().current();
        current.filter(|r| r.is_active())
    }

    pub fn is_active(&self) -> bool {
        self.current().is_some()
    }

    /// A read is opening its engine, so has no reading to peek at yet.
    pub fn is_opening(&self) -> bool {
        self.slot().is_opening()
    }

    /// Pause if playing or loading, resume if paused. `None` when idle.
    pub fn toggle_pause(&self) -> Option<State> {
        let reading = self.current()?;
        let state = reading.toggle_pause();
        log::info!("reading {}: {state:?}", reading.id);
        Some(state)
    }

    /// Skip 5 s forward or back. Does nothing when idle.
    pub fn skip(&self, forward: bool) {
        if let Some(reading) = self.current() {
            let (pos, buffered) = reading.skip(forward);
            log::info!(
                "reading {}: skip to {:.1}s of {:.1}s synthesised",
                reading.id,
                pos.as_secs_f32(),
                buffered.as_secs_f32()
            );
        }
    }

    /// Read the current reading at `speed` from the chunk after the one
    /// playing. Does nothing when idle.
    pub fn set_speed(&self, speed: f32) {
        if let Some(reading) = self.current() {
            reading.set_speed(speed);
        }
    }

    /// The current reading's state, without waking its synthesis worker.
    pub fn peek(&self) -> Option<Peek> {
        let reading = self.slot().current()?;
        let shared = &reading.shared;
        let (state, buffered, position) = shared.peek(|t| (t.state(), t.buffered(), t.position()));
        Some(Peek {
            state,
            buffered,
            position,
            level: shared.level(),
        })
    }
}

/// Runs on the reading's worker thread when it ends.
fn finished(narrator: &Weak<Narrator>, reading: &Reading, outcome: Outcome) {
    let Some(narrator) = narrator.upgrade() else {
        return;
    };
    let current = narrator.slot().clear(reading.id);
    match outcome {
        // Replaced since: whoever replaced it has moved on.
        Outcome::Failed(e) if !current => {
            latency::cancel(reading.shared.trace());
            log::info!(
                "reading {} failed after it was replaced: {}",
                reading.id,
                crate::logging::loggable(&e)
            );
        }
        Outcome::Failed(e) => narrator.fail(reading.shared.trace(), &e),
        _ => narrator.listener.changed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::TimelineSource;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(5);

    fn clip() -> Pcm {
        Pcm {
            samples: vec![7; 100],
            sample_rate: 1000,
            channels: 1,
        }
    }

    fn eventually(f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    /// An engine that fails on chunk `fail_at`, if set.
    struct Fake {
        n: usize,
        fail_at: Option<usize>,
    }

    impl Engine for Fake {
        fn synthesize(&mut self, _: &str, _: TraceId) -> Result<Pcm, String> {
            self.n += 1;
            match self.fail_at {
                Some(n) if n == self.n => Err("network down".into()),
                _ => Ok(clip()),
            }
        }
    }

    fn fake() -> Result<Fake, String> {
        Ok(Fake {
            n: 0,
            fail_at: None,
        })
    }

    /// Says a play is waiting, then waits to be released.
    type Hang = (mpsc::Sender<()>, mpsc::Receiver<()>);

    /// Records what it was asked to play. Tests play it with `drain`.
    #[derive(Clone, Default)]
    struct FakeOutput {
        played: Arc<Mutex<Vec<Arc<Shared>>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        broken: Arc<AtomicBool>,
        /// The next play hangs: it says so, then fails once released.
        hung: Arc<Mutex<Option<Hang>>>,
    }

    impl Output for FakeOutput {
        fn play(&self, shared: Arc<Shared>) -> Started {
            if let Some((waiting, release)) = self.hung.lock().unwrap().take() {
                return Box::new(move || {
                    waiting.send(()).unwrap();
                    release.recv().unwrap();
                    Err("the audio device took too long to open".into())
                });
            }
            if self.broken.load(Ordering::SeqCst) {
                return Box::new(|| Err("audio output unavailable".into()));
            }
            self.played.lock().unwrap().push(shared);
            self.events.lock().unwrap().push("play");
            Box::new(|| Ok(()))
        }
        fn stop(&self) {
            self.events.lock().unwrap().push("stop");
        }
    }

    impl FakeOutput {
        /// Play the last reading started to its end, as fast as possible.
        fn drain(&self) -> usize {
            let shared = self.played.lock().unwrap().last().unwrap().clone();
            TimelineSource::new(shared).filter(|&s| s != 0).count()
        }
    }

    #[derive(Clone, Default)]
    struct Recorder {
        failures: Arc<Mutex<Vec<String>>>,
        changes: Arc<AtomicUsize>,
    }

    impl Listener for Recorder {
        fn changed(&self) {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
        fn failed(&self, error: &str) {
            self.failures.lock().unwrap().push(error.to_string());
        }
    }

    impl Recorder {
        fn failures(&self) -> Vec<String> {
            self.failures.lock().unwrap().clone()
        }
    }

    fn narrator() -> (Arc<Narrator>, FakeOutput, Recorder) {
        let (output, recorder) = (FakeOutput::default(), Recorder::default());
        (
            Narrator::new(output.clone(), recorder.clone()),
            output,
            recorder,
        )
    }

    const TEXT: &str = "One sentence here. Another sentence there. And a third one.";

    #[test]
    fn reads_to_the_end_then_goes_idle() {
        let (n, output, recorder) = narrator();
        n.read(TEXT, fake, TraceId::NONE);
        assert!(n.is_active());
        assert!(!n.is_opening());
        assert!(output.drain() > 0);
        assert!(eventually(|| !n.is_active()));
        assert!(eventually(|| n.peek().is_none()));
        assert!(recorder.failures().is_empty());
    }

    #[test]
    fn an_engine_that_will_not_open_reports_one_failure() {
        let (n, output, recorder) = narrator();
        n.read(TEXT, || Err::<Fake, _>("no voice".into()), TraceId::NONE);
        assert_eq!(recorder.failures(), ["no voice"]);
        assert!(!n.is_opening());
        assert!(!n.is_active());
        assert!(output.played.lock().unwrap().is_empty());
    }

    #[test]
    fn a_chunk_that_fails_part_way_reports_one_failure() {
        let (n, output, recorder) = narrator();
        let open = || {
            Ok(Fake {
                n: 0,
                fail_at: Some(2),
            })
        };
        n.read(TEXT, open, TraceId::NONE);
        assert_eq!(output.drain(), 100, "the first chunk still plays");
        assert!(eventually(|| !recorder.failures().is_empty()));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(recorder.failures(), ["network down"]);
        assert!(eventually(|| !n.is_active()));
    }

    #[test]
    fn broken_audio_output_reports_one_failure() {
        let (n, output, recorder) = narrator();
        output.broken.store(true, Ordering::SeqCst);
        n.read(TEXT, fake, TraceId::NONE);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(recorder.failures(), ["audio output unavailable"]);
        assert!(!n.is_active());
    }

    #[test]
    fn stop_while_the_engine_opens_cancels_the_read() {
        let (n, _output, recorder) = narrator();
        let (opening_tx, opening_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = n.clone();
        let read = std::thread::spawn(move || {
            let open = move || {
                opening_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                fake()
            };
            reader.read(TEXT, open, TraceId::NONE);
        });
        opening_rx.recv_timeout(WAIT).unwrap();
        assert!(n.is_opening());
        n.stop();
        assert!(!n.is_opening(), "Stop ends the opening at once");
        release_tx.send(()).unwrap();
        read.join().unwrap();
        assert!(!n.is_opening());
        assert!(!n.is_active());
        assert!(n.peek().is_none());
        assert!(recorder.failures().is_empty());
    }

    #[test]
    fn a_second_read_replaces_the_first() {
        let (n, output, _recorder) = narrator();
        n.read(TEXT, fake, TraceId::NONE);
        let first = n.current().unwrap();
        n.read("Something else entirely.", fake, TraceId::NONE);
        let second = n.current().unwrap();
        assert!(!first.is_active());
        assert_ne!(first.id, second.id);
        assert_eq!(output.played.lock().unwrap().len(), 2);
        n.stop();
        assert!(!n.is_active());
    }

    #[test]
    fn the_read_key_pauses_and_resumes_a_reading() {
        let (n, _output, _recorder) = narrator();
        assert_eq!(n.toggle_pause(), None, "idle: nothing to pause");
        n.read(TEXT, fake, TraceId::NONE);
        assert!(eventually(|| n
            .peek()
            .is_some_and(|p| p.state == State::Playing)));
        assert_eq!(n.toggle_pause(), Some(State::Paused));
        assert_eq!(n.peek().map(|p| p.state), Some(State::Paused));
        assert_eq!(n.toggle_pause(), Some(State::Playing));
        n.stop();
        assert_eq!(n.toggle_pause(), None);
    }

    #[test]
    fn listener_hears_each_start_and_end_once() {
        let (n, output, recorder) = narrator();
        let changes = || recorder.changes.load(Ordering::SeqCst);
        n.read(TEXT, fake, TraceId::NONE);
        assert_eq!(changes(), 1);
        output.drain();
        assert!(eventually(|| changes() == 2));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(changes(), 2);
    }

    #[test]
    fn output_hears_stop_before_play_and_stop_after() {
        let (n, output, _recorder) = narrator();
        n.read(TEXT, fake, TraceId::NONE);
        n.stop();
        assert_eq!(*output.events.lock().unwrap(), ["stop", "play", "stop"]);
    }

    #[test]
    fn a_read_replaced_while_its_engine_opens_reports_nothing() {
        let (n, _output, recorder) = narrator();
        let (opening_tx, opening_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = n.clone();
        let first = std::thread::spawn(move || {
            let open = move || {
                opening_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Err::<Fake, _>("download failed".into())
            };
            reader.read(TEXT, open, TraceId::NONE);
        });
        opening_rx.recv_timeout(WAIT).unwrap();
        n.read("The newer read.", fake, TraceId::NONE);
        let newer = n.current().unwrap().id;
        release_tx.send(()).unwrap();
        first.join().unwrap();
        assert!(recorder.failures().is_empty());
        assert_eq!(n.current().map(|r| r.id), Some(newer));
        n.stop();
    }

    /// A listener that asks the Narrator about itself, as the app's does.
    struct Curious(Arc<std::sync::OnceLock<Weak<Narrator>>>, Arc<AtomicUsize>);

    impl Listener for Curious {
        fn changed(&self) {
            let n = self.0.get().and_then(Weak::upgrade).unwrap();
            let _ = (n.is_active(), n.peek());
            self.1.fetch_add(1, Ordering::SeqCst);
        }
        fn failed(&self, _: &str) {
            let n = self.0.get().and_then(Weak::upgrade).unwrap();
            let _ = n.is_active();
        }
    }

    #[test]
    fn a_listener_may_call_back_into_the_narrator() {
        let cell = Arc::new(std::sync::OnceLock::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let output = FakeOutput::default();
        let n = Narrator::new(output.clone(), Curious(cell.clone(), calls.clone()));
        cell.set(Arc::downgrade(&n)).unwrap();
        n.read(TEXT, fake, TraceId::NONE);
        n.read(TEXT, || Err::<Fake, _>("no voice".into()), TraceId::NONE);
        n.read(TEXT, fake, TraceId::NONE);
        output.drain();
        assert!(eventually(|| !n.is_active()));
        n.stop();
        assert!(calls.load(Ordering::SeqCst) >= 4);
    }

    #[test]
    fn a_stop_during_a_slow_failing_play_reports_nothing() {
        let (n, output, recorder) = narrator();
        let (waiting_tx, waiting) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *output.hung.lock().unwrap() = Some((waiting_tx, release_rx));
        let reader = n.clone();
        let read = std::thread::spawn(move || reader.read(TEXT, fake, TraceId::NONE));
        waiting.recv_timeout(WAIT).unwrap();
        // The play waits with the lock released: the pill can still look.
        let (peeked_tx, peeked) = mpsc::channel();
        let pill = n.clone();
        std::thread::spawn(move || peeked_tx.send(pill.peek().is_some()).unwrap());
        assert_eq!(peeked.recv_timeout(WAIT), Ok(true), "peek blocked");
        n.stop();
        release.send(()).unwrap();
        read.join().unwrap();
        assert!(recorder.failures().is_empty());
        assert!(!n.is_active());
    }

    #[test]
    fn a_reading_that_fails_after_it_was_replaced_reports_nothing() {
        let (n, _output, recorder) = narrator();
        n.read(TEXT, fake, TraceId::NONE);
        let old = n.current().unwrap();
        n.read(TEXT, fake, TraceId::NONE);
        // As if `old` had failed just before the newer read replaced it.
        finished(&Arc::downgrade(&n), &old, Outcome::Failed("late".into()));
        assert!(recorder.failures().is_empty());
        assert!(n.is_active(), "the newer reading is untouched");
        n.stop();
    }

    #[test]
    fn a_newer_read_survives_an_older_play_failing_late() {
        let (n, output, recorder) = narrator();
        let (waiting_tx, waiting) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *output.hung.lock().unwrap() = Some((waiting_tx, release_rx));
        let reader = n.clone();
        let read = std::thread::spawn(move || reader.read(TEXT, fake, TraceId::NONE));
        waiting.recv_timeout(WAIT).unwrap();
        n.read(TEXT, fake, TraceId::NONE);
        release.send(()).unwrap();
        read.join().unwrap();
        assert!(recorder.failures().is_empty(), "{:?}", recorder.failures());
        assert!(n.is_active(), "the newer reading plays on");
        assert!(output.drain() > 0);
        assert!(eventually(|| !n.is_active()));
        assert!(recorder.failures().is_empty());
    }
}
