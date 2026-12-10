// Browser-only stand-in for the Tauri backend (see main.js). Query: ?decks=2 ?state=reconnecting ?error=1 ?warn=1
import { DEFAULTS } from "./lib/validate.js";
const q = new URLSearchParams(location.search);
let settings = { ...structuredClone(DEFAULTS), decks: Number(q.get("decks")) || 4 };
// ?demo: a MIDI setup filled in (the manual's screenshots use it).
if (q.has("demo")) {
  Object.assign(settings, { midiEnabled: true, midiClock: true, midiTransport: true, midiClockFreeRun: true, groupEaseMs: 500, pauseHotkey: "CmdOrCtrl+Shift+P", pauseMidiPort: "Launchpad", pauseMidiNote: 36, pauseMidiChannel: 0, midiOutput: { name: "USB MIDI Interface", id: "102" } });
  settings.sectionLevels = { ...settings.sectionLevels, Verse: { bank: 1, groups: [100, 60, 0, 0], loops: [] }, Chorus: { bank: 2, groups: [100, 100, 100, 0], loops: [1, 2, 3, 4, 9, 10, 11, 12] }, Drop: { bank: 4, groups: [100, 100, 100, 100], loops: [] } };
}
let running = q.has("running") || q.has("state");
let t0 = Date.now();
let indexUntil = 0; // a manual rebuild shows "Indexing..." for a moment (?state=preparing shows the startup build)
const listeners = new Map(); // callback id -> fn
const cbs = new Map();
let nextId = 1;

const TRACKS = [["Midnight Drive", "Nova Kane", 124.0], ["Sunrise Over The Harbour (Extended Club Mix)", "Lena Ortiz feat. The Understudies", 128.0], ["Untitled Edit", "", 0], ["Gravity Well", "Kite & Compass", 140.0]];

function snapshot() {
  if (!running) return { state: "stopped", running: false, discovering: false, target: "", service: "", oscMsgsPerSec: 0, lastOscAgeSecs: null, decks: [], crossfader: null, reconnects: 0, lastError: q.has("error") ? "OSC port 8000 is already in use" : "", warning: "", saveWarning: "", sectionColors: {}, midiLog: [], lightingPaused: settings.lightingPaused, lightingSkipped: false, index: { building: false, entries: 0, millis: 0 } };
  const t = (Date.now() - t0) / 1000;
  const cycle = ["searching", "connected", "connected", "connected", "reconnecting"];
  const state = q.get("state") || (settings.midiOnly ? "midionly" : cycle[Math.floor(t / 4) % cycle.length]);
  const decks = TRACKS.slice(0, 4).map(([title, artist, bpm], i) => ({
    deck: i + 1, playing: i % 2 === 0, title, artist, bpm, pathStatus: [{ kind: "matched" }, { kind: "ambiguous", n: 2 }, { kind: "missingOnDisk" }, (q.has("approximate") ? { kind: "approximate" } : { kind: "matching" })][i], scripted: i === (q.has("demo") ? 2 : 0), section: ["Chorus", "", "Pre-Chorus", ""][i], driving: i === Math.floor(t / 6) % 3,
    level: i === 3 && q.has("nolevel") ? null : i % 2 === 0 ? 0.5 + 0.4 * Math.sin(t * 3 + i) : 0.05,
    position: i === 2 ? null : i % 2 === 0 ? ((t / (30 + 10 * i)) % 1) : 0.4,
  }));
  return {
    state, running: true, discovering: state === "searching", target: state === "searching" || state === "midionly" ? "" : "192.168.1.20:5000",
    service: state === "searching" || state === "midionly" ? "" : "SoundSwitch", oscMsgsPerSec: q.get("state") === "idle" ? 0 : 42,
    lastOscAgeSecs: q.get("state") === "idle" ? null : 0.3, decks, crossfader: 0.5 + 0.5 * Math.sin(t / 2), reconnects: Math.floor(t / 20),
    sectionColors: { Chorus: "#eb143a" },
    midiLog: settings.midiEnabled ? ["#1 12:00:00.100Z B0 66 7F  CC 102 = 127 (Group 1)  [Verse]", "#2 12:00:00.100Z B0 67 00  CC 103 = 0 (Group 2)  [Verse]", "#3 12:00:00.101Z 90 05 7F  Note 5 on (Bank 1, autoloop 6)  [Verse]", "#4 12:00:00.101Z 80 05 00  Note 5 off (Bank 1, autoloop 6)  [Verse]"] : [],
    index: { building: q.get("state") === "preparing" || Date.now() < indexUntil, entries: 48213, millis: 410 },
    lightingPaused: settings.lightingPaused, lightingSkipped: !settings.lightingPaused && settings.skipScriptedTracks !== false && decks[0].scripted, lastError: "", saveWarning: "", warning: q.has("warn") ? "djay library database not found at /fake/path" : "",
  };
}

const emit = () => listeners.forEach((fn) => fn({ event: "bridge-status", id: 0, payload: snapshot() }));
setInterval(emit, 1000);

const commands = {
  get_settings: () => ({ ...settings }),
  save_settings: ({ settings: s }) => {
    if (s.oscPort < 1 || s.oscPort > 65535) throw "OSC port must be 1-65535";
    settings = s;
  },
  list_midi_inputs: () => ["Launchpad", "IAC Driver Bus 1"],
  list_midi_outputs: () => [{ name: "IAC Driver Bus 1", id: "101" }, { name: "USB MIDI Interface", id: "102" }],
  test_midi_note: ({ note }) => { if (!settings.midiEnabled && !settings.midiClock) throw "The MIDI port isn't open: turn on section lighting or MIDI Clock in the MIDI tab first"; if (note < 0 || note > 127) throw "Note must be 0 to 127"; },
  test_midi_group: ({ group }) => { if (!settings.midiEnabled && !settings.midiClock) throw "The MIDI port isn't open: turn on section lighting or MIDI Clock in the MIDI tab first"; if (group > 3) throw "Group must be 1 to 4"; },
  test_midi_override: () => { if (!settings.midiEnabled && !settings.midiClock) throw "The MIDI port isn't open: turn on section lighting or MIDI Clock in the MIDI tab first"; },
  test_midi_clock: async ({ bpm }) => { if (!settings.midiEnabled && !settings.midiClock) throw "The MIDI port isn't open: turn on section lighting or MIDI Clock in the MIDI tab first"; if (!(bpm >= 20 && bpm <= 300)) throw "Tempo must be 20 to 300 BPM"; await new Promise((r) => setTimeout(r, 8 * 60000 / bpm)); },
  set_lighting_paused: ({ paused }) => { settings.lightingPaused = paused; emit(); },
  start_bridge: ({ settings: s }) => { settings = s; running = true; t0 = Date.now(); emit(); },
  stop_bridge: () => { running = false; emit(); },
  export_soundswitch_mapping: () => "/fake/Desktop/OSC-to-OS2L-Bridge-SoundSwitch-mapping/7ce5eb8b689a957b8032d703a1ace534.dat",
  rebuild_library_index: () => { indexUntil = Date.now() + 1500; emit(); },
  get_status: () => snapshot(),
};

window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (_e, id) => listeners.delete(id) };
window.__TAURI_INTERNALS__ = {
  transformCallback: (fn) => { const id = nextId++; cbs.set(id, fn); return id; },
  invoke: async (cmd, args) => {
    if (cmd === "plugin:event|listen") { const id = nextId++; listeners.set(id, cbs.get(args.handler)); return id; }
    if (cmd === "plugin:event|unlisten") return;
    if (!commands[cmd]) throw `unknown command ${cmd}`;
    return commands[cmd](args);
  },
};
