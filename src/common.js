// What the settings window and the tray popup both need: names, voice
// lists, shortcut labels, speed limits and the engine's status line.
// A classic script, loaded before each page's own.

const isWindows = navigator.userAgent.includes("Windows");
const isMac = navigator.userAgent.includes("Mac");

const NAMES = {
  kokoro: "Kokoro",
  piper: "Local HD",
  openai: "OpenAI",
  elevenlabs: "ElevenLabs",
  local: "System voice",
};

// Voice lists as [group label or "", [[value, name], ...]].
const KOKORO_VOICES = [
  ["American English, female", [["af_heart", "Heart"], ["af_bella", "Bella"], ["af_nicole", "Nicole"], ["af_aoede", "Aoede"], ["af_sarah", "Sarah"]]],
  ["American English, male", [["am_michael", "Michael"], ["am_fenrir", "Fenrir"], ["am_puck", "Puck"]]],
  ["British English", [["bf_emma", "Emma (f)"], ["bf_isabella", "Isabella (f)"], ["bm_george", "George (m)"], ["bm_lewis", "Lewis (m)"]]],
];
const OPENAI_VOICES = [
  ["", ["alloy", "ash", "ballad", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer"].map((v) => [v, v])],
];

// Replace a select's options with `groups`.
function fillOptions(sel, groups) {
  sel.replaceChildren();
  for (const [label, voices] of groups) {
    const parent = label ? Object.assign(document.createElement("optgroup"), { label }) : sel;
    for (const [value, name] of voices) parent.appendChild(new Option(name, value));
    if (label) sel.appendChild(parent);
  }
}

// Select `selected`. A stored voice the list no longer has keeps an option,
// so a save doesn't quietly replace it.
function keepSelected(sel, selected) {
  if (!selected) return;
  sel.value = selected;
  if (sel.value !== selected) {
    sel.appendChild(new Option(selected, selected));
    sel.value = selected;
  }
}

// The Output picker: "System default — its name", then each connected
// device. A saved device that isn't connected keeps its option, marked,
// so plugging it back in reads there again. `list` is null until the
// devices are known, and then nothing is marked. Returns whether the
// saved device is missing.
function fillDevices(sel, list, saved) {
  const devices = list ? list.devices : [];
  const missing = !!list && !!saved && !devices.includes(saved);
  const opts = [[list?.default ? `System default — ${list.default}` : "System default", ""]];
  for (const name of devices) opts.push([name, name]);
  if (saved && !devices.includes(saved)) opts.push([missing ? `${saved} — not connected` : saved, saved]);
  // Rebuilding a select the user has open would close it.
  const key = JSON.stringify(opts);
  if (sel.dataset.opts !== key) {
    sel.replaceChildren(...opts.map(([text, value]) => new Option(text, value)));
    sel.dataset.opts = key;
  }
  sel.value = saved || "";
  sel.title = sel.selectedOptions[0]?.textContent || "";
  return missing;
}

// Shortcuts are Tauri accelerators ("CmdOrControl+Alt+R").
const KEY_NAMES = { CmdOrControl: isMac ? "Cmd" : "Ctrl", Super: isWindows ? "Win" : "Super", Up: "↑", Down: "↓", Left: "←", Right: "→" };
const keyParts = (acc) => acc.split("+").filter(Boolean).map((k) => KEY_NAMES[k] || k);
const display = (acc) => keyParts(acc).join("+");
const SKIP_KEYS = ["CmdOrControl+Alt+Left", "CmdOrControl+Alt+Right"];

// A tap key's name: "rightCtrl" is "Right Ctrl", "f13" is "F13".
const tapName = (id) => id.charAt(0).toUpperCase() + id.slice(1).replace(/[A-Z]/g, " $&");

// The key that reads, pauses and resumes: the tap key if there is one
// (Windows only), else the read shortcut. Returns its parts, or [].
function readKeyParts(s) {
  if (isWindows && s.read_tap_key) return [tapName(s.read_tap_key)];
  return keyParts(s.read_hotkey.trim());
}

// ElevenLabs reads at 1.2x at most (src-tauri/src/tts/elevenlabs.rs).
const SPEED_LIMITS = { elevenlabs: 1.2 };

// Grey out the speeds a provider can't reach. A faster saved speed is kept,
// for when the user switches back. A checked radio stays enabled (only
// marked aria-disabled), because a group whose checked radio is disabled
// drops out of the Tab order. Returns whether the provider has a limit.
function limitSpeedRadios(radios, provider) {
  const limit = SPEED_LIMITS[provider] ?? Infinity;
  for (const r of radios) {
    const over = parseFloat(r.value) > limit + 1e-9;
    r.disabled = over && !r.checked;
    if (over) r.setAttribute("aria-disabled", "true");
    else r.removeAttribute("aria-disabled");
  }
  return limit !== Infinity;
}

function setSpeed(radios, speed) {
  for (const r of radios) r.checked = Math.abs(parseFloat(r.value) - speed) < 0.01;
}

// The engine's state as [text, kind], kind being "", "warn" or "busy".
// `download` is the Kokoro or Local HD model download: its state is
// "" (not known yet), none, loading, failed, ready or missing, with pct.
function engineStatus(provider, hasKey, download) {
  const name = NAMES[provider];
  if (provider === "openai" || provider === "elevenlabs")
    return hasKey[provider] ? [name + " key saved", ""] : [name + " needs a key", "warn"];
  if (provider === "kokoro" || provider === "piper") {
    const d = download;
    if (!d.state) return ["Loading…", "busy"];
    if (d.state === "none") return [name + " not downloaded", "warn"];
    if (d.state === "loading") return [name + " downloading" + (d.pct == null ? "" : ` ${d.pct}%`), "busy"];
    if (d.state === "failed") return [name + " download failed", "warn"];
    if (d.state === "missing") return [name + " engine missing", "warn"];
  }
  return [name + " ready", ""];
}

// Show [text, kind] in a status line: a dot, then the text.
function showStatus(el, [text, kind], detail) {
  el.className = "status" + (kind === "warn" ? " warn" : "");
  el.title = detail || "";
  el.replaceChildren(dot(kind), span(text));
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
