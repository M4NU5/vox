# Glossary

The words the code and its reviews use for Vox's domain.

**Reading**: reading one piece of text aloud. Its chunks are synthesised a little ahead of playback into a Timeline. It ends with an Outcome: Finished, Stopped or Failed. (`reading.rs`)

**Narrator**: owns the one current Reading, the audio output that plays it, and how a failure is reported. Every way to start, stop, pause or skip a reading goes through it. (`narrator.rs`)

**Chunk**: a sentence-sized piece of text from the chunker. Later it also means that piece's audio on the Timeline.

**Timeline**: all the audio for one Reading, plus the play cursor. (`timeline.rs`)

**Provider**: the speech backend chosen in Settings: `openai`, `elevenlabs`, `piper`, `kokoro` or `local`.

**Voice**: a Provider plus the voice chosen for it. Answers what that voice can do: its API key, speeds, whether text is normalised, early start. (`voice.rs`)

**Engine**: an opened Provider that turns one Chunk into audio (`ChunkEngine`). Every Provider has one.

**System voice**: the operating system's own voice (SAPI on Windows, `say` on macOS, espeak on Linux). In code it is the `local` Provider. It renders each Chunk to a WAV file, so it plays as a Reading like the others.

**Local HD**: the UI's name for Piper. It is not the `local` Provider.

**Warm engine**: a Kokoro engine kept loaded for 10 minutes after a Reading. **Prepare** starts one loading early, when the read key goes down.

**Capture**: copying the selection with a simulated Ctrl+C.

**Normalise**: rewriting text into speakable English words (URLs, numbers, code) before an English local voice reads it.

**Pill**: the overlay above the taskbar that shows a Reading's progress and controls. Windows only.

**Tap key**: reading with one tap of a single key, such as Right Ctrl. Windows only.
