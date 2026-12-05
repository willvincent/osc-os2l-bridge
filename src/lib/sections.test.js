import { describe, it, expect } from "vitest";
import { sectionColor, pillColors } from "./sections.js";

const NAMES = ["Intro", "Outro", "Verse", "Pre-Chorus", "Chorus", "Post-Chorus", "Bridge", "Break", "Instrumental", "Groove", "Breakdown", "Buildup", "Drop", "Trim"];

describe("sectionColor", () => {
  it("has a valid #rrggbb color for all 14 sections", () => {
    expect(NAMES).toHaveLength(14);
    for (const n of NAMES) expect(sectionColor(n)).toMatch(/^#[0-9a-f]{6}$/);
  });
  it("returns the known defaults", () => {
    expect(sectionColor("Chorus")).toBe("#d2466e");
    expect(sectionColor("Pre-Chorus")).toBe("#c26401");
    expect(sectionColor("Trim")).toBe("#7f7f86");
  });
  it("ignores case and surrounding whitespace", () => {
    expect(sectionColor("  dRoP ")).toBe("#694dfd");
  });
  it("returns undefined for unknown or empty names", () => {
    expect(sectionColor("Solo")).toBeUndefined();
    expect(sectionColor("")).toBeUndefined();
    expect(sectionColor(undefined)).toBeUndefined();
  });
});

describe("overrides", () => {
  it("take precedence, case-insensitively, and leave other sections on defaults", () => {
    const o = { Chorus: "#eb143a" };
    expect(sectionColor("chorus", o)).toBe("#eb143a");
    expect(sectionColor(" CHORUS ", o)).toBe("#eb143a");
    expect(sectionColor("Drop", o)).toBe("#694dfd");
    expect(sectionColor("Solo", o)).toBeUndefined();
    expect(sectionColor("Chorus", {})).toBe("#d2466e");
    expect(sectionColor("Chorus", null)).toBe("#d2466e");
  });
});

describe("pillColors", () => {
  const L = (h) => [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16) / 255).map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4)).reduce((a, v, i) => a + v * [0.2126, 0.7152, 0.0722][i], 0);
  const ratio = ({ bg, fg }) => { const a = L(bg), b = L(fg === "#fff" ? "#ffffff" : "#111111"); return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05); };
  it("keeps light fills with dark text and darkens mid-tones under white text", () => {
    expect(pillColors("#fddd06")).toEqual({ bg: "#fddd06", fg: "#111" });
    expect(pillColors("#d2466e").fg).toBe("#fff");
    expect(pillColors("#d2466e").bg).not.toBe("#d2466e");
    expect(pillColors("#694dfd")).toEqual({ bg: "#694dfd", fg: "#fff" });
  });
  it("always reaches 4.5:1", () => {
    for (const c of ["#b455ad", "#d2466e", "#0c7af9", "#039771", "#c26401", "#9369bc", "#708195", "#eb143a", "#e27d0b", "#16a0c0", "#7f7f86"]) expect(ratio(pillColors(c))).toBeGreaterThanOrEqual(4.5);
  });
});
