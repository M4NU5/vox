// The tray popup: the reading, the voice and the speed, then Test voice,
// Settings… and Quit. Rust shows it by the tray icon and hides it when it
// loses focus (src-tauri/src/popup.rs).

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const popup = window.__TAURI__.window.getCurrentWindow();

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------------------
// State, refreshed each time the popup opens
// ---------------------------------------------------------------------------
let settings = null;
const hasKey = { openai: false, elevenlabs: false };
// The Kokoro and Local HD downloads, as in the settings window.
const kokoro = { state: "", pct: null };
const piper = { state: "", pct: null };
// From reading_state: idle, starting, playing, paused or catching_up.
let reading = { stage: "idle", position_ms: 0, system: false, live_speed: false };

// The setting that holds each provider's voice. ElevenLabs has a Voice ID
// instead, typed in Settings.
const VOICE_FIELD = { kokoro: "kokoro_voice", piper: "piper_voice", openai: "openai_voice", local: "local_voice" };

// Bumped by each change here and each one from Settings, so a refresh that
// was already fetching doesn't put the older settings back.
let settingsVersion = 0;

async function refresh() {
  // Listed each time it opens, so a headset plugged in since shows up.
  // The rest doesn't wait for it.
  // Calls made while a listing runs share its answer, so answers can't cross.
  invoke("list_output_devices")
    .then((d) => {
      outputDevices = d;
      if (settings) renderOutput();
    })
    .catch((e) => console.error("list_output_devices", e));
  // A change still saving would otherwise come back as the old value. Wait
  // until no more are queued; one made after this bumps the version.
  let pending;
  do {
    pending = saving;
    await pending.catch(() => {});
  } while (pending !== saving);
  const version = settingsVersion;
  const [s, keys] = await Promise.all([invoke("get_settings"), invoke("get_provider_status")]);
  if (version === settingsVersion) settings = s;
  hasKey.openai = keys.has_openai;
  hasKey.elevenlabs = keys.has_elevenlabs;
  await refreshDownload();
  await renderVoice();
  renderOutput();
  render();
}

// Whether the selected model or voice files are on this PC. A download in
// progress keeps showing its progress.
async function refreshDownload() {
  try {
    if (settings.provider === "kokoro" && kokoro.state !== "loading") {
      const st = await invoke("kokoro_status");
      kokoro.state = !st.engine ? "missing" : st.model ? "ready" : "none";
    } else if (settings.provider === "piper" && piper.state !== "loading") {
      const st = await invoke("piper_status", { voice: settings.piper_voice });
      piper.state = st.engine && st.voice ? "ready" : "none";
    }
  } catch (_) {
    /* the status stays as it was */
  }
}

function render() {
  if (!settings) return;
  const p = settings.provider;
  showStatus($("engine-status"), engineStatus(p, hasKey, p === "kokoro" ? kokoro : piper));
  const radios = speedRadios();
  setSpeed(radios, settings.speed);
  // The System voice has its own rate, in Settings.
  $("speed-row").hidden = p === "local";
  $("speed-note").hidden = !limitSpeedRadios(radios, p) || p === "local";
  renderHero();
}

// ---------------------------------------------------------------------------
// Voice
// ---------------------------------------------------------------------------
let filledFor = null;
let piperVoices = null;
let localVoices = null;

async function voiceGroups(provider) {
  if (provider === "kokoro") return KOKORO_VOICES;
  if (provider === "openai") return OPENAI_VOICES;
  if (provider === "piper") {
    // An empty list (a failed call) is asked for again next time.
    if (!piperVoices?.length) piperVoices = await invoke("list_piper_voices").catch(() => []);
    return [["", piperVoices.map((v) => [v.key, v.name])]];
  }
  if (!localVoices?.length) localVoices = await invoke("list_local_voices").catch(() => []);
  return [["", [["", "System default"], ...localVoices.map((v) => [v, v])]]];
}

async function renderVoice() {
  const p = settings.provider;
  const sel = $("voice");
  const field = VOICE_FIELD[p];
  sel.hidden = !field;
  $("voice-id").hidden = !!field;
  if (!field) {
    const id = settings.elevenlabs_voice_id.trim();
    $("voice-id").textContent = id ? `Voice ID ${id.length > 8 ? id.slice(0, 8) + "…" : id}` : "No Voice ID set";
    $("voice-id").title = id;
    return;
  }
  // Refilling a select the user is in would close it, so only on a new provider.
  if (filledFor !== p) {
    const groups = await voiceGroups(p);
    // The provider changed while the list loaded: the newer render fills it.
    if (settings.provider !== p) return;
    fillOptions(sel, groups);
    // Ask again next time if the list didn't come ("System default" is always there).
    const got = { piper: piperVoices, local: localVoices }[p];
    filledFor = !got || got.length ? p : null;
  }
  keepSelected(sel, settings[field]);
  if (p === "local" && !settings[field]) sel.value = "";
  sel.title = sel.selectedOptions[0]?.textContent || "";
}

$("voice").addEventListener("change", (e) => {
  const field = VOICE_FIELD[settings.provider];
  e.target.title = e.target.selectedOptions[0]?.textContent || "";
  change({ [field]: e.target.value });
});

// ---------------------------------------------------------------------------
// Output device
// ---------------------------------------------------------------------------
let outputDevices = null; // null until listed

function renderOutput() {
  $("output-note").hidden = !fillDevices($("output"), outputDevices, settings.output_device);
}

$("output").addEventListener("change", (e) => {
  change({ output_device: e.target.value });
  renderOutput();
});

// ---------------------------------------------------------------------------
// Speed
// ---------------------------------------------------------------------------
const speedRadios = () => document.querySelectorAll('input[name="speed"]');

speedRadios().forEach((r) =>
  r.addEventListener("change", () => {
    limitSpeedRadios(speedRadios(), settings.provider);
    change({ speed: parseFloat(r.value) });
  })
);

// Save only what changed here, so nothing the settings window saved since
// is overwritten. Runs one at a time.
let saving = Promise.resolve();
function change(changes) {
  if (!settings) return; // not loaded yet
  settingsVersion++;
  Object.assign(settings, changes);
  $("save-error").hidden = true;
  saving = saving.then(async () => {
    try {
      await invoke("update_settings", { changes });
    } catch (e) {
      // A shortcut error comes after the settings are written.
      $("save-error").textContent = /^(read|stop) hotkey /.test(e)
        ? "Saved, but a shortcut isn't working. Open Settings to fix it."
        : "Could not save: " + e;
      $("save-error").hidden = false;
      // Show what is stored, not what didn't save.
      settings = await invoke("get_settings").catch(() => settings);
      await renderVoice();
      renderOutput();
      render();
    }
    if (changes.piper_voice) {
      await refreshDownload();
      render();
    }
  });
}

// ---------------------------------------------------------------------------
// The hero: how to read when idle, or the reading and its controls
// ---------------------------------------------------------------------------
const seek = (fwd) =>
  `<svg class="i seek" viewBox="0 0 16 16" aria-hidden="true"><g ${fwd ? 'transform="translate(16 0) scale(-1 1)"' : ""} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2.6A6 6 0 1 1 2.3 6.7"/><path d="M10.1.7 8 2.6l2.1 1.9"/></g><text x="8" y="10.9" font-size="6.4" font-weight="700" text-anchor="middle" font-family="Segoe UI,sans-serif">5</text></svg>`;
const ICONS = {
  play: '<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 2.6v10.8a.6.6 0 0 0 .9.5l8.6-5.4a.6.6 0 0 0 0-1L5.4 2.1a.6.6 0 0 0-.9.5z"/></svg>',
  pause: '<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><rect x="3.5" y="2.5" width="3.2" height="11" rx="1.2"/><rect x="9.3" y="2.5" width="3.2" height="11" rx="1.2"/></svg>',
  stop: '<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><rect x="3.5" y="3.5" width="9" height="9" rx="2"/></svg>',
  back: seek(false),
  fwd: seek(true),
};

// The same keys in any order, as the shortcut plugin compares them.
const sameKeys = (a, b) => {
  const norm = (acc) => acc.split("+").map((k) => (/^(Cmd|Command)?Or(Control|Ctrl)$|^Control$|^Ctrl$/.test(k) ? "Ctrl" : k)).sort().join("+");
  return !!a.trim() && norm(a.trim()) === norm(b.trim());
};

// A button's tooltip: what it does, and its key if it has one.
function tip(label, key) {
  return key ? `${label} (${key})` : label;
}

function button(act, label, icon, key) {
  const b = document.createElement("button");
  b.className = "tb";
  b.dataset.act = act;
  b.setAttribute("aria-label", label);
  b.title = tip(label, key);
  b.innerHTML = icon;
  return b;
}

const clock = (ms) => {
  const s = Math.floor(ms / 1000);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
};

let heroShape = null;
let announced = "";

function renderHero() {
  const hero = $("hero");
  const { stage, system } = reading;
  const active = stage !== "idle";
  // The System voice can't seek, and Starting has nothing to seek yet.
  const shape = !active ? "idle:" + readKeyParts(settings).join("+") : system || stage === "starting" ? "stop" : "full";
  if (shape !== heroShape) {
    const focused = hero.contains(document.activeElement) ? document.activeElement.dataset.act : null;
    buildHero(hero, shape);
    heroShape = shape;
    // Its button can go (Stop ends the reading), so focus doesn't drop to the page.
    if (focused) {
      const same = hero.querySelector(`[data-act="${focused}"]`);
      if (same) same.focus();
      else focusPicker();
    }
  }
  if (active) {
    const time = clock(reading.position_ms);
    const label = {
      starting: "Starting…",
      playing: system ? "Reading" : `Reading ${time}`,
      paused: system ? "Paused" : `Paused ${time}`,
      catching_up: "Catching up…",
    }[stage];
    hero.querySelector(".rl").textContent = label;
    const eq = hero.querySelector(".eq");
    if (eq) eq.className = "eq " + ({ paused: "dots", catching_up: "wave" }[stage] || "");
    const pause = hero.querySelector('[data-act="pause"]');
    if (pause) {
      const paused = stage === "paused";
      const name = paused ? "Resume" : "Pause";
      if (pause.getAttribute("aria-label") !== name) {
        pause.setAttribute("aria-label", name);
        pause.innerHTML = paused ? ICONS.play : ICONS.pause;
      }
      pause.title = tip(name, readKeyParts(settings).join("+"));
    }
    // Settings can change the keys mid-reading.
    hero.querySelector('[data-act="stop"]').title = tip("Stop", display(settings.stop_hotkey.trim()));
  }
  $("next-note").hidden = !active;
  // Speed reaches Kokoro and the cloud voices mid-reading; voice and output never do.
  const note = reading.live_speed ? "Voice and output changes apply to the next reading." : "Applies to the next reading.";
  if ($("next-note").textContent !== note) $("next-note").textContent = note;
  // Say what changed, not each tick of the clock.
  const say = { idle: announced ? "Stopped reading" : "", starting: "Starting", playing: "Reading", paused: "Paused", catching_up: "Catching up" }[stage];
  if (say !== announced) $("announce").textContent = announced = say;
}

function buildHero(hero, shape) {
  hero.className = "hero" + (shape === "full" || shape === "stop" ? " live" : "");
  hero.replaceChildren();
  if (shape.startsWith("idle:")) {
    const p = document.createElement("p");
    const keys = readKeyParts(settings);
    if (!keys.length) {
      p.textContent = "Set a read shortcut in Settings.";
    } else {
      p.append("Select text anywhere, then press ");
      const k = document.createElement("span");
      k.className = "keys-hint";
      keys.forEach((part, i) => {
        if (i) k.append("+");
        k.appendChild(Object.assign(document.createElement("kbd"), { textContent: part }));
      });
      p.appendChild(k);
    }
    hero.appendChild(p);
    return;
  }
  const label = Object.assign(document.createElement("span"), { className: "rl" });
  const stop = button("stop", "Stop", ICONS.stop, display(settings.stop_hotkey.trim()));
  if (shape === "stop") {
    hero.append(label, stop);
    return;
  }
  const eq = Object.assign(document.createElement("span"), { className: "eq", innerHTML: "<i></i>".repeat(5) });
  eq.setAttribute("aria-hidden", "true");
  // A skip key is only registered when Read and Stop leave it free.
  const skipKey = (acc) => ([settings.read_hotkey, settings.stop_hotkey].some((k) => sameKeys(k, acc)) ? "" : display(acc));
  const sep = Object.assign(document.createElement("span"), { className: "sep" });
  const tp = Object.assign(document.createElement("span"), { className: "tp" });
  tp.append(
    button("back", "Back 5 s", ICONS.back, skipKey(SKIP_KEYS[0])),
    button("pause", "Pause", ICONS.pause, readKeyParts(settings).join("+")),
    button("forward", "Forward 5 s", ICONS.fwd, skipKey(SKIP_KEYS[1])),
    sep,
    stop
  );
  hero.append(eq, label, tp);
}

$("hero").addEventListener("click", async (e) => {
  const act = e.target.closest("[data-act]")?.dataset.act;
  if (!act) return;
  if (act === "stop") await invoke("stop_playback");
  else if (act === "pause") await invoke("pause_reading");
  else await invoke("skip_reading", { forward: act === "forward" });
  poll();
});

// The reading changes on its own, so ask while the popup is open. It is
// open only while it has focus: it hides when it loses it.
let polling = null;
async function poll() {
  try {
    reading = await invoke("reading_state");
  } catch (_) {
    return;
  }
  if (settings) renderHero();
}

// ---------------------------------------------------------------------------
// Opening and closing
// ---------------------------------------------------------------------------
function focusPicker() {
  const sel = $("voice");
  if (!sel.hidden) sel.focus();
  else document.querySelector('input[name="speed"]:checked:not([disabled])')?.focus();
}

popup.onFocusChanged(({ payload: focused }) => {
  clearInterval(polling);
  polling = null;
  if (!focused) return;
  focusPicker();
  polling = setInterval(poll, 250);
  poll();
  refresh();
});

// Esc closes it, and gives focus back to the app you were in.
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") invoke("hide_popup");
});

$("test").addEventListener("click", () => {
  if (settings) invoke("test_voice", { settings }).then(poll);
});
$("settings").addEventListener("click", () => invoke("open_settings"));
$("quit").addEventListener("click", () => invoke("quit_app"));

// Rust sizes the window to the page and keeps it by the tray icon.
new ResizeObserver(() => {
  invoke("fit_popup", { height: Math.ceil($("pop").getBoundingClientRect().height) });
}).observe($("pop"));

// The settings window changed something: show it here too.
listen("settings-changed", async (e) => {
  if (e.payload.from === popup.label) return;
  settingsVersion++;
  settings = e.payload.settings;
  await refreshDownload();
  await renderVoice();
  renderOutput();
  render();
});

// A download, started here or by a reading, shows its progress.
const progress = (d) => (e) => {
  d.state = "loading";
  d.pct = e.payload?.pct ?? null;
  render();
};
const done = (d) => async (e) => {
  d.pct = null;
  d.state = e.payload?.ok ? "" : "failed";
  if (settings && e.payload?.ok) await refreshDownload();
  render();
};
listen("kokoro-progress", progress(kokoro));
listen("kokoro-done", done(kokoro));
listen("hd-progress", progress(piper));
listen("hd-done", done(piper));

refresh();
