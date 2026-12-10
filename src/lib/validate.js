import { SECTIONS } from "./sections.js";
// Mirrors the backend rules in src-tauri/src/settings.rs (the backend stays the authority).

// Every section starts at 100% on all four groups with no bank, as in Settings::default().
// Clone before putting it in state (structuredClone): the nested table must never be shared.
export const DEFAULTS = {
  oscPort: 8000, decks: 4, target: "auto", serviceFilter: "", manualAddr: "", midiOnly: false, dbPath: "", autoStart: false, midiEnabled: false, midiOutput: null, midiClock: false, midiTransport: false, midiClockFreeRun: false, lightingPaused: false, pauseHotkey: "", pauseMidiPort: "", pauseMidiNote: null, pauseMidiChannel: null, skipScriptedTracks: true, placeholderPaths: true, titleLengthMatch: true, lightOffsetMs: 0, groupEaseMs: 0,
  sectionLevels: Object.fromEntries(SECTIONS.map((n) => [n, { bank: null, groups: [100, 100, 100, 100] }])),
  bpmRanges: [],
};

export function portError(v) {
  const n = typeof v === "string" ? (v.trim() === "" ? NaN : Number(v)) : v;
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? "" : "Enter a port from 1 to 65535.";
}

function validIPv4(s) {
  const p = s.split(".");
  return p.length === 4 && p.every((x) => /^(0|[1-9]\d{0,2})$/.test(x) && Number(x) <= 255);
}

function validIPv6(s) {
  const dbl = s.split("::");
  if (dbl.length > 2) return false;
  const all = dbl.flatMap((part) => (part === "" ? [] : part.split(":")));
  let count = all.length;
  if (all[all.length - 1]?.includes(".")) {
    if (!validIPv4(all.pop())) return false;
    count += 1; // an embedded IPv4 fills two groups
  }
  if (!all.every((g) => /^[0-9a-fA-F]{1,4}$/.test(g))) return false;
  return dbl.length === 2 ? count < 8 : count === 8;
}

const ADDR_HELP = "Use HOST:PORT, e.g. 192.168.1.20:5000. Put IPv6 in brackets, e.g. [fe80::1%4]:5000.";

export function addrError(raw) {
  const a = raw.trim();
  if (a === "") return "Enter the SoundSwitch address as HOST:PORT.";
  const i = a.lastIndexOf(":");
  if (i < 0) return ADDR_HELP;
  const host = a.slice(0, i);
  const port = a.slice(i + 1);
  let ok;
  if (host.startsWith("[")) {
    if (!host.endsWith("]")) return ADDR_HELP;
    const [ip, zone, ...rest] = host.slice(1, -1).split("%");
    if (rest.length) return ADDR_HELP;
    // The zone must be the numeric interface index, not a name like en0.
    if (zone !== undefined && (!/^\d+$/.test(zone) || Number(zone) > 4294967295)) return "The IPv6 zone must be a number, e.g. [fe80::1%4]:5000.";
    ok = validIPv6(ip);
  } else {
    ok = host !== "" && !host.includes(":");
  }
  if (!ok) return ADDR_HELP;
  return /^\d+$/.test(port) && portError(port) === "" ? "" : "The port must be 1 to 65535.";
}

/** A section level cell: blank, or a whole percent 0-100. */
export function levelError(v) {
  if (v === null || v === undefined || v === "") return "";
  return Number.isInteger(v) && v >= 0 && v <= 100 ? "" : "Enter a whole number from 0 to 100.";
}

/** Light timing: a whole number of ms, -200 to 500. */
export function offsetError(v) {
  const n = typeof v === "string" ? (v.trim() === "" ? NaN : Number(v)) : v;
  return Number.isInteger(n) && n >= -200 && n <= 500 ? "" : "Enter a whole number from -200 to 500.";
}

/** Group fader easing: a whole number of ms, 0 (off) to 10000. */
export function easeError(v) {
  const n = typeof v === "string" ? (v.trim() === "" ? NaN : Number(v)) : v;
  return Number.isInteger(n) && n >= 0 && n <= 10000 ? "" : "Enter a whole number from 0 to 10000.";
}

/** A section bank: blank, or a whole number 1-4. */
export function bankError(v) {
  if (v === null || v === undefined || v === "") return "";
  return Number.isInteger(v) && v >= 1 && v <= 4 ? "" : "Bank must be 1 to 4.";
}

/** A section's loop subset: absent or empty (all 32), else whole numbers 1-32 (the backend sorts and dedups). */
export function loopsError(v) {
  if (v === null || v === undefined) return "";
  return Array.isArray(v) && v.every((k) => Number.isInteger(k) && k >= 1 && k <= 32) ? "" : "Loops must be 1 to 32.";
}

export function sectionNameError(name) {
  return SECTIONS.some((s) => s.toLowerCase() === String(name).toLowerCase()) ? "" : `Unknown section: ${name}`;
}

/** The first problem in one section table (name -> {bank, groups, loops}), or "". */
function sectionsError(table) {
  for (const [name, cfg] of Object.entries(table ?? {})) {
    const m = sectionNameError(name) || bankError(cfg?.bank) || loopsError(cfg?.loops) || (cfg?.groups ?? []).map(levelError).find(Boolean);
    if (m) return m;
  }
  return "";
}

const tenth = (v) => Math.round(v * 10) / 10;
const bound = (v) => (v === null || v === undefined || v === "" ? null : Number(v));

/** Beats a MIDI Clock test sends at `bpm`: about 16 s (a receiver's tempo lock needs ~10 s), at least 8. Same as
 *  `test_beats` in src-tauri/src/midi.rs. */
export function testBeats(bpm) {
  return Math.max(8, Math.round((Number(bpm) * 16) / 60));
}

/** The Test MIDI Clock tempo: 20-300 BPM, at most one decimal. Returns an error text or "". */
export function testBpmError(v) {
  const n = typeof v === "string" && v.trim() === "" ? NaN : Number(v);
  if (!Number.isFinite(n) || n < 20 || n > 300 || tenth(n) !== n) return "Tempo must be 20 to 300 BPM (one decimal at most)";
  return "";
}

/** One BPM range: bounds 1-999 (a blank end is open, at least one set), From below To, valid section table. */
export function bpmRangeError(r) {
  const [lo, hi] = [bound(r?.min), bound(r?.max)];
  if (lo === null && hi === null) return "A BPM range needs a From or a To.";
  if ([lo, hi].some((v) => v !== null && !(tenth(v) >= 1 && tenth(v) <= 999))) return "BPM range limits must be 1 to 999.";
  if (lo !== null && hi !== null && tenth(lo) >= tenth(hi)) return "BPM range: From must be below To.";
  return sectionsError(r?.sections);
}

/** Every range valid and no two overlapping (half-open: one ending where another starts is fine). */
export function bpmRangesError(ranges) {
  const list = ranges ?? [];
  const bad = list.map(bpmRangeError).find(Boolean);
  if (bad) return bad;
  const span = (r) => [bound(r.min) === null ? -Infinity : tenth(bound(r.min)), bound(r.max) === null ? Infinity : tenth(bound(r.max))];
  const overlap = list.some((a, i) => list.slice(i + 1).some((b) => span(a)[0] < span(b)[1] && span(b)[0] < span(a)[1]));
  return overlap ? "BPM ranges overlap." : "";
}

/** Field-level messages; an empty object means the settings are valid. */
export function validate(s) {
  const e = {};
  const p = portError(s.oscPort);
  if (p) e.oscPort = p;
  if (![2, 4].includes(Number(s.decks))) e.decks = "Choose 2 or 4 decks.";
  if (s.target === "manual" && !s.midiOnly) {
    const a = addrError(s.manualAddr ?? "");
    if (a) e.manualAddr = a;
  }
  const o = offsetError(s.lightOffsetMs);
  if (o) e.lightOffsetMs = o;
  const ee = easeError(s.groupEaseMs);
  if (ee) e.groupEaseMs = ee;
  const m = sectionsError(s.sectionLevels);
  if (m) e.sectionLevels = m;
  const rm = bpmRangesError(s.bpmRanges);
  if (rm) e.bpmRanges = rm;
  return e;
}
