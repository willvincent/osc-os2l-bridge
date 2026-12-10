import { describe, expect, test } from "vitest";
import { pruneDismissed } from "./notices.js";
import { SECTIONS } from "./sections.js";
import { addrError, testBpmError, testBeats, easeError, bankError, bpmRangesError, levelError, loopsError, offsetError, portError, sectionNameError, validate, DEFAULTS } from "./validate.js";

describe("validate", () => {
  test("ports", () => {
    for (const ok of [1, 8000, 65535, "9000"]) expect(portError(ok)).toBe("");
    for (const bad of [0, 65536, 1.5, null, "", "x", -1]) expect(portError(bad)).not.toBe("");
  });
  test("light offset", () => {
    for (const ok of [-200, 0, 5, 500, "-20"]) expect(offsetError(ok), String(ok)).toBe("");
    for (const bad of [-201, 501, 2.5, null, "", "x"]) expect(offsetError(bad), String(bad)).not.toBe("");
    expect(validate({ ...DEFAULTS, lightOffsetMs: 501 }).lightOffsetMs).toBeTruthy();
    expect(validate(DEFAULTS)).toEqual({});
  });
  test("group ease", () => {
    for (const ok of [0, 500, 10000, "250"]) expect(easeError(ok), String(ok)).toBe("");
    for (const bad of [-1, 10001, 2.5, null, "", "x"]) expect(easeError(bad), String(bad)).not.toBe("");
    expect(validate({ ...DEFAULTS, groupEaseMs: 10001 }).groupEaseMs).toBeTruthy();
  });
  test("addresses", () => {
    for (const ok of ["host:5000", "192.168.1.20:5000", "[::1]:8000", "[fe80::1%4]:5000", "[2001:db8::ff00:42:8329]:1", "[::ffff:1.2.3.4]:9", " h:1 "]) expect(addrError(ok), ok).toBe("");
    for (const bad of ["", "host", "host:0", "host:65536", ":5000", "fe80::1:5000", "[::1]", "[fe80::1%en0]:5000", "[fe80::1%99999999999]:5", "[1:2:3]:5", "[::1:::2]:5", "h:x"]) expect(addrError(bad), bad).not.toBe("");
  });
  test("embedded IPv4", () => {
    expect(addrError("[::ffff:10.1.1.1]:5000")).toBe("");
    for (const bad of ["[::ffff:010.1.1.1]:5000", "[::ffff:1.1.1.256]:5000", "[::ffff:1.1.1]:5000"]) expect(addrError(bad), bad).not.toBe("");
  });
  test("dismissals", () => {
    const d = new Set(["a", "b"]);
    expect(pruneDismissed(d, ["a", "b", "c"])).toBe(d);
    expect([...pruneDismissed(d, ["b"])]).toEqual(["b"]);
    expect(pruneDismissed(d, []).size).toBe(0);
  });
  // Same as defaults() in src-tauri/src/settings.rs.
  test("default section table", () => {
    expect(Object.keys(DEFAULTS.sectionLevels)).toEqual(SECTIONS);
    for (const cfg of Object.values(DEFAULTS.sectionLevels)) expect(cfg).toEqual({ bank: null, groups: [100, 100, 100, 100] });
  });
  test("scripted tracks are skipped by default", () => expect(DEFAULTS.skipScriptedTracks).toBe(true));
  test("placeholder paths are on by default", () => expect(DEFAULTS.placeholderPaths).toBe(true));
  test("title and length matching is on by default", () => expect(DEFAULTS.titleLengthMatch).toBe(true));
  test("lighting is not paused by default", () => expect(DEFAULTS.lightingPaused).toBe(false));
  test("MIDI clock options are off by default", () => {
    expect(DEFAULTS.midiClock).toBe(false);
    expect(DEFAULTS.midiTransport).toBe(false);
    expect(DEFAULTS.midiClockFreeRun).toBe(false);
  });
  test("test clock tempo is 20-300 with one decimal", () => {
    for (const ok of [20, 120, 128.5, 300, "99.9"]) expect(testBpmError(ok)).toBe("");
    for (const bad of [19.9, 300.1, 0, -5, NaN, "", null, 120.25, "abc"]) expect(testBpmError(bad)).toBeTruthy();
  });
  test("test clock runs about 16 s, at least 8 beats (as test_beats in midi.rs)", () => {
    expect(testBeats(128)).toBe(34);
    expect(testBeats(126)).toBe(34);
    expect(testBeats(300)).toBe(80);
    expect(testBeats(20)).toBe(8);
    expect(testBeats("120")).toBe(32);
  });
  test("settings", () => {
    expect(validate(DEFAULTS)).toEqual({});
    expect(validate({ ...DEFAULTS, decks: 3 }).decks).toBeTruthy();
    expect(validate({ ...DEFAULTS, target: "manual" }).manualAddr).toBeTruthy();
    expect(validate({ ...DEFAULTS, target: "auto", manualAddr: "junk" })).toEqual({});
    expect(validate({ ...DEFAULTS, target: "manual", manualAddr: "junk", midiOnly: true })).toEqual({});
  });
  // Same cases as section_level_validation in src-tauri/src/settings.rs.
  test("section levels", () => {
    for (const [name, v] of [["Verse", 0], ["chorus", 100], ["PRE-CHORUS", 50], ["Trim", 1]]) {
      expect(sectionNameError(name) || levelError(v), `${name} ${v}`).toBe("");
      expect(validate({ ...DEFAULTS, sectionLevels: { [name]: { bank: null, groups: [v, null, null, null] } } })).toEqual({});
    }
    expect(levelError(null)).toBe("");
    expect(levelError("")).toBe("");
    for (const [name, v] of [["Verse", 101], ["Nope", 50], ["", 50], ["Pre Chorus", 50], ["Verse", -1], ["Verse", 50.5]]) {
      expect(validate({ ...DEFAULTS, sectionLevels: { [name]: { bank: null, groups: [v, null, null, null] } } }).sectionLevels, `${name} ${v}`).toBeTruthy();
    }
  });
  // Same cases as bank_validation in src-tauri/src/settings.rs.
  test("section banks", () => {
    for (const b of [null, 1, 2, 3, 4]) {
      expect(validate({ ...DEFAULTS, sectionLevels: { Verse: { bank: b, groups: [null, null, null, null] } } }), `${b}`).toEqual({});
    }
    expect(bankError("")).toBe("");
    for (const b of [0, 5, 255, -1, 1.5]) {
      expect(validate({ ...DEFAULTS, sectionLevels: { Verse: { bank: b, groups: [null, null, null, null] } } }).sectionLevels, `${b}`).toBeTruthy();
    }
  });
  test("section loop subsets", () => {
    const cfg = (loops) => validate({ ...DEFAULTS, sectionLevels: { Verse: { bank: 3, groups: [null, null, null, null], loops } } });
    for (const ok of [undefined, [], [1], [5, 1, 5], Array.from({ length: 32 }, (_, i) => i + 1)]) expect(cfg(ok), JSON.stringify(ok)).toEqual({});
    for (const bad of [[0], [33], [1.5], [-1], "5", [null]]) expect(cfg(bad).sectionLevels, JSON.stringify(bad)).toBeTruthy();
    expect(loopsError([32])).toBe("");
  });
  // Same cases as bpm_range_validation in src-tauri/src/settings.rs.
  test("bpm ranges", () => {
    const rs = (...p) => p.map(([min, max, sections]) => ({ min, max, sections }));
    const [N, a, b, c] = [null, 100, 125, 150];
    for (const ok of [[[N, a]], [[a, N]], [[1, 999]], [[N, a], [a, b], [b, N]], [[b, c], [N, a]], [[N, "100"]]]) expect(bpmRangesError(rs(...ok)), JSON.stringify(ok)).toBe("");
    expect(validate(DEFAULTS).bpmRanges).toBeUndefined();
    for (const bad of [[[N, N]], [[0, a]], [[a, 1000]], [[b, a]], [[a, a]], [[N, b], [a, c]], [[N, a], [N, b]], [[a, N], [b, N]], [[N, a], [50, N]], [[a, c], [b, 130]], [[a, b], [a, b]], [["", ""]]]) {
      expect(bpmRangesError(rs(...bad)), JSON.stringify(bad)).toBeTruthy();
    }
    // rounding to a tenth first: 99.95 -> 100, 100.0000001 -> 100, so these touch
    expect(bpmRangesError(rs([N, 99.95], [100.0000001, N]))).toBe("");
    expect(bpmRangesError(rs([N, b], [a, c]))).toMatch(/overlap/);
    expect(validate({ ...DEFAULTS, bpmRanges: rs([N, b], [a, c]) }).bpmRanges).toBeTruthy();
    const withSection = (name, cfg) => bpmRangesError(rs([N, a, { [name]: cfg }]));
    expect(withSection("chorus", { bank: 2, groups: [1, null, null, null], loops: [3, 1] })).toBe("");
    expect(withSection("Nope", { bank: 2 })).toBeTruthy();
    expect(withSection("Verse", { bank: 5 })).toBeTruthy();
    expect(withSection("Verse", { loops: [33] })).toBeTruthy();
  });
});
