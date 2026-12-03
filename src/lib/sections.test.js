import { describe, it, expect } from "vitest";
import { sectionColor, textColor, withAlpha } from "./sections.js";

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

describe("textColor", () => {
  it("uses dark text on light colors and white on dark ones", () => {
    for (const c of ["#fddd06", "#f2b50a", "#0de486", "#0bddf3", "#f17906"]) expect(textColor(c)).toBe("#111");
    for (const c of ["#694dfd", "#d2466e", "#017efd", "#039771"]) expect(textColor(c)).toBe("#fff");
  });
});

describe("withAlpha", () => {
  it("converts hex to rgba", () => {
    expect(withAlpha("#0c7af9", 0.5)).toBe("rgba(12, 122, 249, 0.5)");
    expect(withAlpha("#FFFFFF", 0.25)).toBe("rgba(255, 255, 255, 0.25)");
  });
  it("returns undefined for invalid input", () => {
    for (const v of [undefined, null, "", "red", "#abc", "#12345g", "0c7af9"]) expect(withAlpha(v, 0.5)).toBeUndefined();
  });
});
