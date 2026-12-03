import { describe, it, expect } from "vitest";
import { sectionColor } from "./sections.js";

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
