import { SECTIONS } from "./sections.js";
// Mirrors the backend rules in src-tauri/src/settings.rs (the backend stays the authority).

// Every section starts at 100% on all four groups with no bank, as in Settings::default().
// Clone before putting it in state (structuredClone): the nested table must never be shared.
export const DEFAULTS = {
  oscPort: 8000, decks: 4, target: "auto", serviceFilter: "", manualAddr: "", dbPath: "", autoStart: false, midiEnabled: false, lightingPaused: false, skipScriptedTracks: true, placeholderPaths: true,
  sectionLevels: Object.fromEntries(SECTIONS.map((n) => [n, { bank: null, groups: [100, 100, 100, 100] }])),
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

/** Field-level messages; an empty object means the settings are valid. */
export function validate(s) {
  const e = {};
  const p = portError(s.oscPort);
  if (p) e.oscPort = p;
  if (![2, 4].includes(Number(s.decks))) e.decks = "Choose 2 or 4 decks.";
  if (s.target === "manual") {
    const a = addrError(s.manualAddr ?? "");
    if (a) e.manualAddr = a;
  }
  for (const [name, cfg] of Object.entries(s.sectionLevels ?? {})) {
    const m = sectionNameError(name) || bankError(cfg?.bank) || loopsError(cfg?.loops) || (cfg?.groups ?? []).map(levelError).find(Boolean);
    if (m) e.sectionLevels = m;
  }
  return e;
}
