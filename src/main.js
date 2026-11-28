const { invoke } = window.__TAURI__.core;
const opener = window.__TAURI__.opener;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const isWindows = navigator.userAgent.includes("Windows");
const isMac = navigator.userAgent.includes("Mac");

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------
let currentProvider = "kokoro";
// The shortcuts, as Tauri accelerators ("CmdOrControl+Alt+R").
const hotkeys = { read: "", stop: "" };
const hasKey = { openai: false, elevenlabs: false };
// A model download: none | loading | failed | ready | missing (Kokoro's
// engine), plus the progress or error that goes with it.
const kokoro = { state: "", pct: null, message: "", error: "" };
const piper = { state: "", pct: null, message: "", error: "", voice: "" };

const NAMES = {
  kokoro: "Kokoro",
  piper: "Local HD",
  openai: "OpenAI",
  elevenlabs: "ElevenLabs",
  local: "System voice",
};
const HINTS = {
  kokoro:
    "The best free voice. Kokoro runs on this PC. The model (about 350 MB) downloads once, then works offline. Beta: each reading takes a few seconds to start.",
  piper:
    "A free, natural voice that runs offline. The engine and voice (about 50 MB) download once on first use. The Voice files row shows the voice you have selected.",
  local: `No API key needed. Uses the voice built into ${isWindows ? "Windows" : "your system"}.`,
};

// ---------------------------------------------------------------------------
// Load
// ---------------------------------------------------------------------------
async function boot() {
  try {
    const s = await invoke("get_settings");
    applySettings(s);
    await refreshKeyStatus();
    await loadLocalVoices(s.local_voice);
    await loadPiperVoices(s.piper_voice);
    await refreshPiperStatus();
    await refreshKokoroStatus();
    // Only now do the pages take input and changes save: before this,
    // half-filled fields would overwrite the stored settings.
    loaded = true;
    $("pages").inert = false;
    setSave("Saved");
  } catch (e) {
    setSave("Could not load settings: " + e, true);
  }
}

function applySettings(s) {
  currentProvider = s.provider;
  $("provider").value = s.provider;
  showPanel(s.provider);

  keepSelected($("openai-model"), s.openai_model);
  keepSelected($("openai-voice"), s.openai_voice);
  keepSelected($("elevenlabs-model"), s.elevenlabs_model);
  $("elevenlabs-voice").value = s.elevenlabs_voice_id;
  keepSelected($("kokoro-voice"), s.kokoro_voice);
  $("local-rate").value = s.local_rate;
  $("rate-out").textContent = s.local_rate;

  setSpeed(s.speed);
  limitSpeeds(s.provider);
  $("restore-clipboard").checked = s.restore_clipboard;
  $("show-pill").checked = s.show_pill;
  $("launch-startup").checked = s.launch_at_startup;

  hotkeys.read = s.read_hotkey;
  hotkeys.stop = s.stop_hotkey;
  renderHotkey("read");
  renderHotkey("stop");
  $("read-tap-key").value = s.read_tap_key;
}

function gatherSettings() {
  return {
    provider: currentProvider,
    read_hotkey: hotkeys.read,
    stop_hotkey: hotkeys.stop,
    read_tap_key: $("read-tap-key").value,
    restore_clipboard: $("restore-clipboard").checked,
    show_pill: $("show-pill").checked,
    speed: currentSpeed(),
    launch_at_startup: $("launch-startup").checked,
    openai_model: $("openai-model").value,
    openai_voice: $("openai-voice").value,
    elevenlabs_model: $("elevenlabs-model").value,
    elevenlabs_voice_id: $("elevenlabs-voice").value.trim(),
    piper_voice: $("piper-voice").value,
    kokoro_voice: $("kokoro-voice").value,
    local_voice: $("local-voice").value,
    local_rate: parseInt($("local-rate").value, 10),
  };
}

// ---------------------------------------------------------------------------
// Sidebar pages: a vertical tab list with arrow-key navigation
// ---------------------------------------------------------------------------
const tabs = [...document.querySelectorAll('[role="tab"]')];

function selectTab(tab, focus) {
  for (const t of tabs) {
    const on = t === tab;
    t.setAttribute("aria-selected", String(on));
    t.tabIndex = on ? 0 : -1;
    $(t.getAttribute("aria-controls")).hidden = !on;
  }
  if (focus) tab.focus();
}

for (const t of tabs) {
  t.addEventListener("click", () => selectTab(t));
  t.addEventListener("keydown", (e) => {
    const i = tabs.indexOf(t);
    const to = {
      ArrowDown: i + 1,
      ArrowRight: i + 1,
      ArrowUp: i - 1,
      ArrowLeft: i - 1,
      Home: 0,
      End: tabs.length - 1,
    }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    selectTab(tabs[(to + tabs.length) % tabs.length], true);
  });
}

// ---------------------------------------------------------------------------
// Saving: every change saves at once. The footer says what happened.
// ---------------------------------------------------------------------------
let loaded = false;
let saveQueued = false;
let saving = Promise.resolve();

// Saves run one at a time, and changes made while one runs share the next.
function save() {
  if (!loaded || saveQueued) return;
  saveQueued = true;
  saving = saving.then(async () => {
    saveQueued = false;
    const sent = gatherSettings();
    try {
      await invoke("save_settings", { new: sent });
      const read = sent.read_hotkey.trim();
      // register_hotkeys skips a stop shortcut that matches the read one.
      if (read && sent.stop_hotkey.trim() === read)
        setSave(`Saved, but Stop reading does nothing: it uses ${display(read)}, the read shortcut.`, true);
      else setSave("Saved");
    } catch (e) {
      showSaveError(String(e), sent);
    }
  });
}

// save_settings writes the file before it registers the shortcuts, so a
// shortcut error means the settings were saved but that shortcut is dead.
// The errors read "read hotkey '<keys>': <cause>" or "stop hotkey …"
// (lib.rs register_hotkeys), and a read error also leaves the stop
// shortcut unregistered, because register_hotkeys stops at the first error.
// global-hotkey says "HotKey already registered" when another app holds
// the keys.
function showSaveError(err, sent) {
  const m = /^(read|stop) hotkey /.exec(err);
  if (!m) {
    setSave("Could not save: " + err, true);
    return;
  }
  const read = sent.read_hotkey.trim();
  const stop = sent.stop_hotkey.trim();
  const failed = m[1] === "read" ? read : stop;
  const dead = m[1] === "read" ? [read] : [];
  if (stop && stop !== read) dead.push(stop);
  const keys = dead.map(display).join(" and ");
  const why = /already registered/i.test(err)
    ? `Another app is using ${display(failed)}.`
    : `Vox can't use ${display(failed)}. Pick another.`;
  setSave(`Saved, but ${keys} ${dead.length > 1 ? "aren't" : "isn't"} working. ${why}`, true, err);
}

function setSave(text, isError, detail) {
  const el = $("save-status");
  el.className = "status" + (isError ? " warn" : "");
  el.title = detail || "";
  el.replaceChildren(dot(isError ? "warn" : ""), span(text));
}

const dot = (kind) => {
  const i = document.createElement("i");
  i.className = "dot " + (kind || "");
  return i;
};
const span = (text) => {
  const s = document.createElement("span");
  s.textContent = text;
  return s;
};

// Everything but the API keys saves on change. Text fields fire change when
// they lose focus (or on Enter); the range fires it on release.
document.addEventListener("change", (e) => {
  if (e.target.matches("input.key")) return;
  save();
});

// Closing the window only hides it, and a text field doesn't fire change
// when the whole window loses focus, so save a typed Voice ID then too.
const saveTypedField = () => {
  if (document.activeElement && document.activeElement.matches("input.voice-id")) save();
};
window.addEventListener("blur", saveTypedField);
document.addEventListener("visibilitychange", saveTypedField);

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------
function showPanel(provider) {
  document.querySelectorAll(".provider-panel").forEach((p) => {
    p.hidden = p.dataset.provider !== provider;
  });
  $("eng-hint").textContent = HINTS[provider] || "";
  // The System voice has its own rate control; everything else uses speed.
  $("speed-row").hidden = provider === "local";
  limitSpeeds(provider);
  renderEngineStatus();
}

$("provider").addEventListener("change", (e) => {
  currentProvider = e.target.value;
  showPanel(currentProvider);
  if (currentProvider === "piper") refreshPiperStatus();
  if (currentProvider === "kokoro") refreshKokoroStatus();
});

// The engine's state, in the sidebar footer.
function renderEngineStatus() {
  const name = NAMES[currentProvider];
  let text = name + " ready";
  let kind = "";
  if (currentProvider === "openai" || currentProvider === "elevenlabs") {
    if (hasKey[currentProvider]) text = name + " key saved";
    else [text, kind] = [name + " needs a key", "warn"];
  } else if (currentProvider === "kokoro" || currentProvider === "piper") {
    const d = currentProvider === "kokoro" ? kokoro : piper;
    if (!d.state) [text, kind] = ["Loading…", "busy"];
    else if (d.state === "none") [text, kind] = [name + " not downloaded", "warn"];
    else if (d.state === "loading")
      [text, kind] = [name + " downloading" + (d.pct == null ? "" : ` ${d.pct}%`), "busy"];
    else if (d.state === "failed") [text, kind] = [name + " download failed", "warn"];
    else if (d.state === "missing") [text, kind] = [name + " engine missing", "warn"];
  }
  const el = $("engine-status");
  el.className = "status" + (kind === "warn" ? " warn" : "");
  el.replaceChildren(dot(kind), span(text));
}

// ---------------------------------------------------------------------------
// Speed
// ---------------------------------------------------------------------------
const speedRadios = () => document.querySelectorAll('input[name="speed"]');
// ElevenLabs reads at 1.2x at most (src-tauri/src/tts/elevenlabs.rs).
const SPEED_LIMITS = { elevenlabs: 1.2 };

function setSpeed(speed) {
  for (const r of speedRadios()) r.checked = Math.abs(parseFloat(r.value) - speed) < 0.01;
}

function currentSpeed() {
  const r = document.querySelector('input[name="speed"]:checked');
  return r ? parseFloat(r.value) : 1.0;
}

// Grey out the speeds a provider can't reach, and say why. A faster saved
// speed is kept, for when the user switches back.
// A checked radio stays enabled (only marked aria-disabled), because a
// group whose checked radio is disabled drops out of the Tab order.
function limitSpeeds(provider) {
  const limit = SPEED_LIMITS[provider] ?? Infinity;
  for (const r of speedRadios()) {
    const over = parseFloat(r.value) > limit + 1e-9;
    r.disabled = over && !r.checked;
    if (over) r.setAttribute("aria-disabled", "true");
    else r.removeAttribute("aria-disabled");
  }
  $("speed-note").hidden = limit === Infinity;
}
speedRadios().forEach((r) => r.addEventListener("change", () => limitSpeeds(currentProvider)));

// ---------------------------------------------------------------------------
// API keys: saved with their own button, or Enter in the field
// ---------------------------------------------------------------------------
async function refreshKeyStatus() {
  const status = await invoke("get_provider_status");
  hasKey.openai = status.has_openai;
  hasKey.elevenlabs = status.has_elevenlabs;
  for (const provider of ["openai", "elevenlabs"]) {
    if ($(`${provider}-key`).value.trim()) setKeyStatus(provider, "Not saved yet. Press Enter or Save key.", "warn");
    else if (hasKey[provider]) setKeyStatus(provider, "Key saved.", "");
    else setKeyStatus(provider, "No key saved yet.", "warn");
  }
  renderEngineStatus();
}

function setKeyStatus(provider, text, kind) {
  $(`${provider}-key-status`).textContent = text;
  $(`${provider}-key-note`).className = kind || "";
  renderKeyButton(provider);
}

// Save key needs something to save. Deleting a stored key (set_api_key
// with "") is its own Remove link, shown while a key is stored.
function renderKeyButton(provider) {
  const empty = !$(`${provider}-key`).value.trim();
  document.querySelector(`[data-savekey="${provider}"]`).disabled = empty;
  document.querySelector(`[data-removekey="${provider}"]`).hidden = !hasKey[provider];
}

async function saveKey(provider) {
  const input = $(`${provider}-key`);
  const key = input.value.trim();
  try {
    await invoke("set_api_key", { provider, key });
    input.value = "";
    await refreshKeyStatus();
  } catch (e) {
    setKeyStatus(provider, "Could not save the key: " + e, "warn");
  }
}

// Removing a key can't be undone, so it takes a second click.
document.querySelectorAll("[data-removekey]").forEach((a) => {
  let armed;
  const disarm = () => {
    clearTimeout(armed);
    armed = null;
    a.textContent = "Remove";
  };
  a.addEventListener("blur", disarm);
  a.addEventListener("click", async (e) => {
    e.preventDefault();
    const provider = a.dataset.removekey;
    if (!armed) {
      a.textContent = "Click again to remove the key";
      armed = setTimeout(disarm, 4000);
      return;
    }
    disarm();
    try {
      await invoke("set_api_key", { provider, key: "" });
      await refreshKeyStatus();
    } catch (err) {
      setKeyStatus(provider, "Could not remove the key: " + err, "warn");
    }
  });
});

document.querySelectorAll("[data-savekey]").forEach((btn) => {
  btn.addEventListener("click", () => saveKey(btn.dataset.savekey));
});
document.querySelectorAll("input.key").forEach((input) => {
  input.addEventListener("input", () => {
    const provider = input.id.replace("-key", "");
    if (input.value.trim()) setKeyStatus(provider, "Not saved yet. Press Enter or Save key.", "warn");
    else refreshKeyStatus();
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && input.value.trim()) saveKey(input.id.replace("-key", ""));
  });
});

// ---------------------------------------------------------------------------
// Voice lists. A stored voice the list no longer has keeps an option, so a
// save doesn't quietly replace it.
// ---------------------------------------------------------------------------
function keepSelected(sel, selected) {
  if (!selected) return;
  sel.value = selected;
  if (sel.value !== selected) {
    const opt = document.createElement("option");
    opt.value = selected;
    opt.textContent = selected;
    sel.appendChild(opt);
    sel.value = selected;
  }
}

async function loadLocalVoices(selected) {
  const sel = $("local-voice");
  try {
    const voices = await invoke("list_local_voices");
    for (const v of voices) {
      const opt = document.createElement("option");
      opt.value = v;
      opt.textContent = v;
      sel.appendChild(opt);
    }
  } catch (_) {
    /* best effort */
  }
  keepSelected(sel, selected);
}

// Without `selected`, keeps whatever is selected when the list arrives.
async function loadPiperVoices(selected) {
  const sel = $("piper-voice");
  try {
    const voices = await invoke("list_piper_voices");
    if (selected === undefined) selected = sel.value;
    sel.innerHTML = "";
    for (const v of voices) {
      const opt = document.createElement("option");
      opt.value = v.key;
      opt.textContent = v.name + (v.installed ? "  ✓" : "");
      opt.dataset.name = v.name;
      sel.appendChild(opt);
    }
  } catch (_) {
    /* best effort */
  }
  keepSelected(sel, selected ?? sel.value);
}

const piperName = (key) => {
  const opt = [...$("piper-voice").options].find((o) => o.value === key);
  return (opt && opt.dataset.name) || key;
};

// ---------------------------------------------------------------------------
// Model downloads: one row per engine, in the states the design shows
// ---------------------------------------------------------------------------
function renderDownload(id, d, prefix) {
  const status = $(`${id}-status`);
  const btn = $(`${id}-download`);
  const prog = $(`${id}-prog`);
  // Local HD reports per voice, so its status names the voice.
  const say = (s) => (prefix ? `${prefix}: ${s[0].toLowerCase()}${s.slice(1)}` : s);
  let text = "";
  let kind = "";
  btn.hidden = true;
  prog.hidden = true;
  if (d.state === "none") {
    [text, kind] = ["Not downloaded", "warn"];
    btn.hidden = false;
    btn.textContent = "Download";
  } else if (d.state === "loading") {
    text = d.pct != null ? `Downloading ${d.pct}%` : d.message || "Starting download…";
    prog.hidden = false;
    // A step without a percent (unpacking) keeps the bar where it was.
    if (d.pct != null) prog.setAttribute("aria-valuenow", String(d.pct));
    else prog.removeAttribute("aria-valuenow");
    prog.firstElementChild.style.width = `${d.bar || 0}%`;
  } else if (d.state === "failed") {
    [text, kind] = [`Download failed: ${d.error}`, "warn"];
    btn.hidden = false;
    btn.textContent = "Try again";
  } else if (d.state === "ready") {
    [text, kind] = ["Downloaded, ready offline", "ok"];
  } else if (d.state === "missing") {
    [text, kind] = ["Engine missing. Reinstall Vox.", "warn"];
  }
  status.textContent = d.state === "missing" ? text : say(text);
  status.className = kind;
  status.title = d.state === "failed" ? d.error : "";
  renderEngineStatus();
}

// The progress events carry { message, pct }; pct is null for steps
// without a size, like unpacking.
const progress = (d, payload) => {
  if (d.state !== "loading") d.bar = 0;
  d.state = "loading";
  d.pct = payload && payload.pct != null ? payload.pct : null;
  if (d.pct != null) d.bar = d.pct;
  d.message = (payload && payload.message) || "";
};

// Kokoro: runs in the bundled vox-engine; the model downloads once.
const renderKokoro = () => renderDownload("kokoro", kokoro, "");

async function refreshKokoroStatus() {
  if (kokoro.state === "loading") return; // keep showing download progress
  try {
    const st = await invoke("kokoro_status");
    if (kokoro.state === "loading") return; // a download started meanwhile
    kokoro.state = !st.engine ? "missing" : st.model ? "ready" : "none";
    renderKokoro();
  } catch (_) {
    /* ignore */
  }
}

$("kokoro-download").addEventListener("click", async () => {
  if (kokoro.state === "loading") return;
  progress(kokoro, null);
  renderKokoro();
  try {
    await invoke("ensure_kokoro");
  } catch (e) {
    Object.assign(kokoro, { state: "failed", error: String(e) });
    renderKokoro();
  }
});

// A reading can start the download too; these events come either way.
listen("kokoro-progress", (e) => {
  progress(kokoro, e.payload);
  renderKokoro();
});
listen("kokoro-done", async (e) => {
  if (e.payload && e.payload.ok) {
    kokoro.state = "";
    await refreshKokoroStatus();
  } else {
    Object.assign(kokoro, { state: "failed", error: (e.payload && e.payload.error) || "unknown error" });
    renderKokoro();
  }
});

// Local HD (Piper): the engine and each voice download on first use.
const renderPiper = () =>
  renderDownload(
    "piper",
    piper,
    // A download, or its failure, belongs to the voice it was for.
    piperName((piper.state === "loading" || piper.state === "failed") && piper.voice ? piper.voice : $("piper-voice").value)
  );

let piperBusy = false; // the panel started a download and waits for hd-done

async function refreshPiperStatus() {
  if (piper.state === "loading") return; // keep showing download progress
  try {
    const st = await invoke("piper_status", { voice: $("piper-voice").value });
    if (piper.state === "loading") return; // a download started meanwhile
    piper.state = st.engine && st.voice ? "ready" : "none";
    renderPiper();
  } catch (_) {
    /* ignore */
  }
}

$("piper-download").addEventListener("click", async () => {
  if (piperBusy) return;
  piperBusy = true;
  // Try again retries the voice that failed.
  if (!(piper.state === "failed" && piper.voice)) piper.voice = $("piper-voice").value;
  progress(piper, null);
  renderPiper();
  try {
    await invoke("ensure_piper", { voice: piper.voice });
  } catch (e) {
    piperBusy = false;
    Object.assign(piper, { state: "failed", error: String(e) });
    renderPiper();
  }
});

$("piper-voice").addEventListener("change", () => {
  if (piper.state !== "loading") piper.state = "";
  refreshPiperStatus();
});

// A reading can download a voice too. Its failure ends with hd-done (as the
// panel's download does), but its success doesn't, so outside a panel
// download, watch the files and call it done once they are there. Silence
// is not the end: a slow download can go quiet, and offering Download then
// would start a second one on the same files.
let piperWatch = null;

async function piperFinished() {
  clearInterval(piperWatch);
  piperWatch = null;
  piper.state = "";
  await loadPiperVoices();
  await refreshPiperStatus();
}

function watchPiper() {
  if (piperWatch) return;
  piperWatch = setInterval(async () => {
    if (piperBusy) {
      clearInterval(piperWatch);
      piperWatch = null;
      return;
    }
    try {
      const st = await invoke("piper_status", { voice: piper.voice });
      if (st.engine && st.voice) return piperFinished();
    } catch (_) {
      /* keep watching */
    }
  }, 2000);
}

listen("hd-progress", (e) => {
  if (!piperBusy && piper.state !== "loading") piper.voice = $("piper-voice").value;
  progress(piper, e.payload);
  renderPiper();
  if (!piperBusy) watchPiper();
});
listen("hd-done", async (e) => {
  // A reading's failure can come with no progress first: it is then about
  // the selected voice.
  if (!piperBusy && piper.state !== "loading") piper.voice = $("piper-voice").value;
  piperBusy = false;
  clearInterval(piperWatch);
  piperWatch = null;
  if (e.payload && e.payload.ok) {
    piper.state = "";
    await loadPiperVoices();
    await refreshPiperStatus();
  } else {
    Object.assign(piper, { state: "failed", error: (e.payload && e.payload.error) || "unknown error" });
    renderPiper();
  }
});

// ---------------------------------------------------------------------------
// System voice rate
// ---------------------------------------------------------------------------
$("local-rate").addEventListener("input", (e) => {
  $("rate-out").textContent = e.target.value;
});

// ---------------------------------------------------------------------------
// Shortcut recorder: click, then press the keys. Esc cancels.
// ---------------------------------------------------------------------------
const KEY_NAMES = { CmdOrControl: isMac ? "Cmd" : "Ctrl", Super: isWindows ? "Win" : "Super", Up: "↑", Down: "↓", Left: "←", Right: "→" };
const keyParts = (acc) => acc.split("+").filter(Boolean).map((k) => KEY_NAMES[k] || k);
const display = (acc) => keyParts(acc).join("+");

function renderHotkey(which, recording) {
  const btn = $(`${which}-hotkey`);
  btn.classList.toggle("rec", !!recording);
  if (recording) {
    btn.replaceChildren(Object.assign(document.createElement("span"), { className: "rec-text", textContent: "Press keys…" }));
    return;
  }
  const parts = keyParts(hotkeys[which]);
  if (!parts.length) {
    btn.replaceChildren(Object.assign(document.createElement("span"), { className: "none", textContent: "Not set" }));
    return;
  }
  btn.replaceChildren(...parts.map((p) => Object.assign(document.createElement("kbd"), { textContent: p })));
}

// Windows (VK codes) and X11 (keysyms) find letters and most punctuation
// by the layout, so name those by the character typed, as this recorder
// always did (on AZERTY the key labelled A is A). Everything else uses the
// physical key name (e.code), which global-hotkey parses: the top-row
// digits (always VK_0 to VK_9), the numpad, and anything but a letter typed
// with Ctrl+Alt on Windows, which is AltGr there (Ctrl+Alt+E types "€").
// macOS registers by position, so it always uses e.code.
function keyToAccelerator(e) {
  // Ignore pure modifier presses (AltGr reports key "AltGraph", so go by code).
  if (/^(Control|Alt|Shift|Meta|OS)(Left|Right)?$/.test(e.code) || e.key === "AltGraph") return null;
  // Shift alone isn't enough: Shift+A would stop you typing a capital A.
  // Shift with an F key is fine, as before.
  const fKey = /^F\d+$/.test(e.code);
  if (!(e.ctrlKey || e.metaKey || e.altKey || (e.shiftKey && fKey))) return null;
  const mods = [];
  // On a Mac, Cmd is CmdOrControl. On Windows, Win is Super, not Ctrl.
  if (e.ctrlKey || (isMac && e.metaKey)) mods.push("CmdOrControl");
  if (e.metaKey && !isMac) mods.push("Super");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");

  const map = { ArrowUp: "Up", ArrowDown: "Down", ArrowLeft: "Left", ArrowRight: "Right", Escape: "Esc" };
  const typed = e.key.length === 1 ? e.key.toUpperCase() : "";
  // Ctrl+Alt is AltGr on Windows: a plain letter still names its key, but
  // a symbol it types ("€") doesn't.
  const altGr = isWindows && e.ctrlKey && e.altKey && !/^[A-Z]$/.test(typed);
  const byChar = !isMac && !altGr && !/^(Digit|Numpad)/.test(e.code);
  const key = byChar && /^[A-Z0-9`\\[\],\-.'\/;=]$/.test(typed)
    ? typed
    : map[e.code] || e.code.replace(/^Key(?=[A-Z]$)|^Digit(?=\d$)/, "");
  return key ? [...mods, key].join("+") : null;
}

let recording = null;

function stopRecording() {
  if (!recording) return;
  const which = recording;
  recording = null;
  renderHotkey(which);
}

for (const which of ["read", "stop"]) {
  const btn = $(`${which}-hotkey`);
  btn.addEventListener("click", () => {
    if (recording === which) return stopRecording();
    stopRecording();
    recording = which;
    btn.focus(); // macOS web views don't focus a clicked button
    renderHotkey(which, true);
  });
  btn.addEventListener("blur", stopRecording);
  btn.addEventListener("keydown", (e) => {
    if (recording !== which) return;
    // Tab and Shift+Tab leave the recorder (blur stops it), as anywhere else.
    if (e.key === "Tab" && !(e.ctrlKey || e.metaKey || e.altKey)) return;
    e.preventDefault();
    const plain = !(e.ctrlKey || e.metaKey || e.altKey || e.shiftKey);
    if (e.key === "Escape" && plain) return stopRecording();
    const acc = keyToAccelerator(e);
    if (!acc) return; // keep listening until a key with Ctrl, Alt or Win
    hotkeys[which] = acc;
    stopRecording();
    save();
  });
}

$("skip-keys").textContent = `${display("CmdOrControl+Alt+Left")} and ${display("CmdOrControl+Alt+Right")}`;

// The single-key tap and the reading pill are Windows only.
if (!isWindows) {
  $("read-tap-key-field").hidden = true;
  $("tap-hint").hidden = true;
  $("show-pill-field").hidden = true;
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------
$("test-btn").addEventListener("click", async () => {
  if (!loaded) return; // the fields aren't filled in yet
  try {
    await invoke("test_voice", { settings: gatherSettings() });
  } catch (e) {
    setSave("Test failed: " + e, true);
  }
});

$("stop-btn").addEventListener("click", () => invoke("stop_playback"));

// External links via the OS browser.
document.querySelectorAll("[data-open]").forEach((a) => {
  a.addEventListener("click", (e) => {
    e.preventDefault();
    opener.openUrl(a.dataset.open);
  });
});

boot();
